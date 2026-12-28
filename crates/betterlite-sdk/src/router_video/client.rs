pub mod pool;
mod provider;

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_remix_call::config::DEFAULT_TIMEOUT_SECONDS;
use betterlite_core::api::video_router_calls::types::{VideoCallKind as Kind, VideoUpload};
use betterlite_core::operation::video_edit::Job;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::logging_pre_post::env::{DebugSettings, GlobalFlags, PrePostEnv};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::videos::VideoOptions;
use betterlite_redact::secret::Redactor;
use serde::{Serialize, de::DeserializeOwned};

use self::pool::{Pool, Transport};
use super::executor::{VideoEntries, VideoEntry};
use super::{Arc, JsonValue, RequestMap, VideoCallArgs, VideoReply, async_trait, plain_error};
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::router_container::stack::logging_state;

// Pull the optional fields named by each SDK signature before forwarding the remaining kwargs.
macro_rules! read_args {
    ($fields:expr, $ty:ident, $rest:ident; $($named:ident),+; $($key:ident: $value:expr),+ $(,)?) => {
        $ty {
            $($key: $value,)+
            $($named: $fields.take(stringify!($named))?,)+
            $rest: $fields.kwargs()?,
        }
    };
}

mod calls;
mod edits;

pub struct VideoClient {
    pub pool: Pool,
    pub ids: Box<dyn IdSource>,
    pub clock: Box<dyn WrapperClock>,
    pub catalog: CatalogTables,
    pub redactor: Arc<Redactor>,
    pub settings: Settings,
    pub timeout_seconds: f64,
    pub python_router: bool,
    pub drop_params: bool,
}

struct Entry {
    sdk: Arc<VideoClient>,
    kind: Kind,
}

impl VideoClient {
    #[must_use]
    pub fn entries(self) -> VideoEntries {
        let sdk = Arc::new(self);
        let entry = |kind| {
            Arc::new(Entry {
                sdk: Arc::clone(&sdk),
                kind,
            })
        };
        VideoEntries {
            generation: entry(Kind::Generation),
            list: entry(Kind::List),
            status: entry(Kind::Status),
            content: entry(Kind::Content),
            remix: entry(Kind::Remix),
            create_character: entry(Kind::CreateCharacter),
            get_character: entry(Kind::GetCharacter),
            edit: entry(Kind::Edit),
            extension: entry(Kind::Extension),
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
    pub(super) sdk: &'sdk VideoClient,
    pub(super) clients: &'sdk Transport,
    pub(super) upload: Option<VideoUpload>,
}

#[async_trait]
impl VideoEntry for Entry {
    async fn call(&self, mut args: VideoCallArgs) -> Answer {
        if let Some(JsonValue::Object(headers)) = args.fields.get_mut("extra_headers") {
            // The transport reapplies extras after OpenAI validates the deployment key.
            headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        }
        let session = self.prepare(args)?;
        match self.kind {
            Kind::Generation | Kind::List => {
                let snapshot = self.sdk.catalog.model_cost.load();
                let context = self.sdk.catalog.context(&snapshot);
                if self.kind == Kind::Generation {
                    session.generation(&context).await
                } else {
                    session.list(&context).await
                }
            }
            Kind::Status | Kind::Content => session.retrieve(self.kind == Kind::Content).await,
            Kind::Remix => session.remix().await,
            Kind::CreateCharacter => edits::create_character(session).await,
            Kind::GetCharacter => edits::get_character(session).await,
            Kind::Edit => edits::change(session, Job::Edit).await,
            Kind::Extension => edits::change(session, Job::Extension).await,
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
            .map_err(|_invalid| invalid("request_timeout"))?;
        let provider = Provider {
            sdk,
            clients: sdk.pool.select(fields.get("ssl_verify"))?,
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

pub(super) struct Fields(pub(super) VideoOptions);

impl Fields {
    pub(super) fn generation_request(
        mut self,
        provider: &Provider<'_>,
    ) -> Result<VideoGenerationRequest, ErrorClass> {
        Ok(read_args!(self, VideoGenerationRequest, kwargs;
            model, size, user, custom_llm_provider, extra_headers, extra_body, extra_query;
            prompt: self.required("prompt")?,
            seconds: self.seconds()?,
            timeout: Some(self.timeout_seconds()?),
            input_reference: self.media("input_reference", provider)?,
        ))
    }

    fn take<T>(&mut self, key: &'static str) -> Result<Option<T>, ErrorClass>
    where
        T: DeserializeOwned,
    {
        match self.0.remove(key) {
            None => Ok(None),
            Some(value) => serde_json::from_value(value).map_err(|_invalid| invalid(key)),
        }
    }

    fn required(&mut self, key: &'static str) -> Result<String, ErrorClass> {
        if let Some(JsonValue::String(text)) = self.0.remove(key) {
            Ok(text)
        } else {
            Err(invalid(key))
        }
    }

    fn duration(&mut self) -> Result<Option<Duration>, ErrorClass> {
        self.take("timeout")?
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_invalid| invalid("timeout"))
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

fn json<T>(value: &T) -> Answer
where
    T: Serialize,
{
    serde_json::to_value(value)
        .map(VideoReply::Json)
        .map_err(|error| plain_error(&error.to_string()))
}
