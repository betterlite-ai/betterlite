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
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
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

// Pull the fields named by each SDK signature before forwarding the remaining kwargs.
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

struct Entry(Arc<VideoClient>, Kind);

impl VideoClient {
    #[must_use]
    pub fn entries(self) -> VideoEntries {
        let sdk = Arc::new(self);
        let entry = |kind| Arc::new(Entry(Arc::clone(&sdk), kind));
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
        let Self(sdk, kind) = self;
        let policy = args.fields.remove("ssl_verify");
        let clients = sdk.pool.select(policy.as_ref());
        let session = self.prepare(args, &clients)?;
        let answer = match kind {
            Kind::Generation => session.generation().await,
            Kind::List => session.list().await,
            Kind::Status | Kind::Content => session.retrieve(*kind == Kind::Content).await,
            Kind::Remix => session.remix().await,
            Kind::CreateCharacter => edits::create_character(session).await,
            Kind::GetCharacter => edits::get_character(session).await,
            Kind::Edit => edits::change(session, Job::Edit).await,
            Kind::Extension => edits::change(session, Job::Extension).await,
        };
        if let (true, Err(error)) = (clients.requested.into_inner(), clients.clients) {
            return Err(error);
        }
        answer
    }
}

impl Entry {
    fn prepare<'sdk>(
        &'sdk self,
        mut args: VideoCallArgs,
        clients: &'sdk Transport,
    ) -> Result<Session<'sdk>, ErrorClass> {
        let Self(sdk, kind) = self;
        let clock = sdk.clock.as_ref();
        let fields = args.fields;
        let call_id = fields.get("litellm_call_id").and_then(JsonValue::as_str);
        let logging = logging_state(kind.name(), call_id, &sdk.redactor, sdk.ids.as_ref(), clock)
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
        Ok(Session {
            provider: Provider {
                sdk,
                clients,
                upload: args.uploads.pop(),
            },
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
        if let Some(value @ JsonValue::Number(_)) = self.0.get_mut("seconds") {
            *value = JsonValue::String(value.to_string());
        }
        Ok(read_args!(self, VideoGenerationRequest, kwargs;
            prompt, model, size, user, seconds, custom_llm_provider, extra_headers, extra_body, extra_query;
            timeout: Some(self.timeout_seconds()?),
            input_reference: self.media("input_reference", provider)?,
        ))
    }

    fn take<T>(&mut self, key: &'static str) -> Result<T, ErrorClass>
    where
        T: DeserializeOwned,
    {
        serde_json::from_value(self.0.remove(key).unwrap_or_default())
            .map_err(|_invalid| invalid(key))
    }

    fn duration(&mut self) -> Result<Option<Duration>, ErrorClass> {
        self.take::<Option<f64>>("timeout")?
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_invalid| invalid("timeout"))
    }

    // The SDK treats None as the configured timeout, while these signatures default to 600.
    fn timeout_seconds(&mut self) -> Result<f64, ErrorClass> {
        self.take::<Option<f64>>("timeout")
            .map(|value| value.unwrap_or(DEFAULT_TIMEOUT_SECONDS))
    }

    fn media(
        &mut self,
        key: &'static str,
        provider: &Provider<'_>,
    ) -> Result<Option<SuppliedMedia>, ErrorClass> {
        if let Some(upload) = &provider.upload {
            return Ok(Some(SuppliedMedia::Bytes(upload.bytes.clone())));
        }
        Ok(self.take::<Option<String>>(key)?.map(SuppliedMedia::Text))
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
