mod calls;
mod edits;
pub mod pool;
mod provider;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_remix_call::config::DEFAULT_TIMEOUT_SECONDS;
use betterlite_core::api::video_router_calls::types::{
    VideoCallArgs, VideoCallKind, VideoReply, VideoUpload,
};
use betterlite_core::operation::video_edit::Job;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::videos::VideoOptions;
use betterlite_redact::secret::Redactor;
use serde::Serialize;
use serde::de::DeserializeOwned;

use self::pool::{Pool, Transport};
use super::executor::{VideoEntries, VideoEntry};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::router_container::stack::logging_state;

pub struct VideoClient {
    pub pool: Pool,
    pub ids: Box<dyn IdSource>,
    pub clock: Box<dyn WrapperClock>,
    pub catalog: CatalogTables,
    pub redactor: Arc<Redactor>,
    pub settings: Settings,
    pub timeout_seconds: f64,
    pub drop_params: bool,
}

struct Entry {
    sdk: Arc<VideoClient>,
    kind: VideoCallKind,
}

impl VideoClient {
    #[must_use]
    pub fn entries(self) -> VideoEntries {
        let sdk = Arc::new(self);
        let entry = |kind| -> Arc<dyn VideoEntry> {
            Arc::new(Entry {
                sdk: Arc::clone(&sdk),
                kind,
            })
        };
        VideoEntries {
            generation: entry(VideoCallKind::Generation),
            list: entry(VideoCallKind::List),
            status: entry(VideoCallKind::Status),
            content: entry(VideoCallKind::Content),
            remix: entry(VideoCallKind::Remix),
            create_character: entry(VideoCallKind::CreateCharacter),
            get_character: entry(VideoCallKind::GetCharacter),
            edit: entry(VideoCallKind::Edit),
            extension: entry(VideoCallKind::Extension),
        }
    }
}

type Answer = Result<VideoReply, ErrorClass>;

struct Session<'sdk> {
    sdk: &'sdk VideoClient,
    fields: Fields,
    provider: Provider<'sdk>,
    logging: Mutex<LoggingState>,
    env: PrePostEnv<'sdk>,
    timeout: Duration,
}

pub(super) struct EditLog<'call, 'sdk> {
    pub(super) state: &'call Mutex<LoggingState>,
    pub(super) env: &'call PrePostEnv<'sdk>,
}

pub(super) struct Provider<'sdk> {
    pub(super) settings: &'sdk Settings,
    pub(super) clients: &'sdk Transport,
    pub(super) upload: Option<VideoUpload>,
}

#[async_trait]
impl VideoEntry for Entry {
    async fn call(&self, mut args: VideoCallArgs) -> Answer {
        // The transport reapplies extra headers after OpenAI validates the deployment key.
        if let Some(JsonValue::Object(headers)) = args.fields.get_mut("extra_headers") {
            headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        }
        let session = self.prepare(args)?;
        match self.kind {
            VideoCallKind::Generation | VideoCallKind::List => {
                let snapshot = self.sdk.catalog.model_cost.load();
                let context = self.sdk.catalog.context(&snapshot);
                if self.kind == VideoCallKind::Generation {
                    session.generation(&context).await
                } else {
                    session.list(&context).await
                }
            }
            VideoCallKind::Status | VideoCallKind::Content => {
                session.retrieve(self.kind == VideoCallKind::Content).await
            }
            VideoCallKind::Remix => session.remix().await,
            VideoCallKind::CreateCharacter => session.create_character().await,
            VideoCallKind::GetCharacter => session.get_character().await,
            VideoCallKind::Edit => session.change(Job::Edit).await,
            VideoCallKind::Extension => session.change(Job::Extension).await,
        }
    }
}

impl Entry {
    fn prepare(&self, mut args: VideoCallArgs) -> Result<Session<'_>, ErrorClass> {
        let sdk = self.sdk.as_ref();
        let clock = sdk.clock.as_ref();
        let fields = args.fields;
        let call_id = fields.get("litellm_call_id").and_then(JsonValue::as_str);
        let kind = self.kind.name();
        let logging = logging_state(kind, call_id, &sdk.redactor, sdk.ids.as_ref(), clock)
            .map_err(|error| plain_error(&error.to_string()))?;
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &sdk.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: clock.now(),
        };
        let timeout = Duration::try_from_secs_f64(sdk.timeout_seconds)
            .map_err(|_| invalid("request_timeout"))?;
        let provider = Provider {
            settings: &sdk.settings,
            clients: sdk
                .pool
                .select(fields.get("ssl_verify").and_then(JsonValue::as_bool))?,
            upload: args.uploads.pop(),
        };
        Ok(Session {
            sdk,
            provider,
            fields: Fields(fields),
            logging,
            env,
            timeout,
        })
    }
}

// Pull only the named arguments for this signature. The rest travel as kwargs, including deployment settings.
pub(super) struct Fields(pub(super) VideoOptions);

impl Fields {
    fn take<T: DeserializeOwned>(&mut self, key: &'static str) -> Result<Option<T>, ErrorClass> {
        match self.0.remove(key) {
            None => Ok(None),
            Some(value) => serde_json::from_value(value).map_err(|_| invalid(key)),
        }
    }

    fn required(&mut self, key: &'static str) -> Result<String, ErrorClass> {
        match self.take(key)? {
            Some(value) => Ok(value),
            None => Err(invalid(key)),
        }
    }

    fn duration(&mut self) -> Result<Option<Duration>, ErrorClass> {
        self.take("timeout")?
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_| invalid("timeout"))
    }

    // The SDK treats None as the configured timeout, while these signatures default to 600.
    fn timeout_seconds(&mut self) -> Result<f64, ErrorClass> {
        self.take("timeout")
            .map(|value| value.unwrap_or(DEFAULT_TIMEOUT_SECONDS))
    }

    fn seconds(&mut self) -> Result<Option<String>, ErrorClass> {
        if let Some(JsonValue::Number(number)) = self.0.get("seconds") {
            let text = number.to_string();
            self.0.remove("seconds");
            return Ok(Some(text));
        }
        self.take("seconds")
    }

    fn media(
        &mut self,
        key: &'static str,
        provider: &Provider<'_>,
    ) -> Result<Option<SuppliedMedia>, ErrorClass> {
        if let Some(upload) = &provider.upload {
            return Ok(Some(SuppliedMedia::Bytes(upload.bytes.clone())));
        }
        Ok(self.take(key)?.map(SuppliedMedia::Text))
    }

    fn kwargs(self) -> Result<RequestMap, ErrorClass> {
        serde_json::from_value(JsonValue::Object(self.0))
            .map_err(|error| plain_error(&format!("the video arguments do not convert: {error}")))
    }
}

fn invalid(key: &str) -> ErrorClass {
    let message = format!("missing or invalid video argument '{key}'");
    let details = ResponseDetails::for_provider(message, None, "");
    ErrorClass::BadRequest(Box::new(details))
}

fn json<T: Serialize>(value: &T) -> Answer {
    serde_json::to_value(value)
        .map(VideoReply::Json)
        .map_err(|error| plain_error(&error.to_string()))
}
