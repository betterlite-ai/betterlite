use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::gateway_provider_keys::Settings as SectionSettings;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_provider::gateway_provider_dispatch::call::CompletionCall;
use betterlite_provider::gateway_provider_dispatch::handler::{
    ChatCompletionHandler, HandlerError,
};
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use chrono::DateTime;
use secrecy::SecretString;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Mutex as AsyncMutex;

use super::input::Case;

const INIT: &str = r#"{"model":"oracle","call_type":"completion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;
const NOW: &str = "2026-01-01T00:00:05+00:00";

struct Discard;

impl LogSink for Discard {
    fn emit(&self, _record: LogRecord) {}
}

pub(super) fn logging(
    redactor: &Redactor,
) -> Result<(LoggingState, PrePostEnv<'_>), Box<HelperError>> {
    let init = serde_json::from_str::<LoggingInit>(INIT).or_value_error()?;
    let state = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        redactor,
        || String::from("trace"),
        Duration::default,
    )
    .or_value_error()?;
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags {
            log_raw_request_response: true,
            turn_off_message_logging: false,
        },
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor,
        log: &Discard,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: DateTime::parse_from_rfc3339(NOW).or_value_error()?,
    };
    Ok((state, env))
}

pub(super) fn environment(case: &Case) -> BTreeMap<String, String> {
    case.env
        .iter()
        .filter(|(_name, value)| !value.is_empty())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

pub(super) fn inputs(
    case: &Case,
) -> Result<(Runtime, LiveSecrets, SectionSettings), Box<HelperError>> {
    let runtime = Builder::new_current_thread().build().or_value_error()?;
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(case.env.clone())),
    };
    let nonempty = |value: Option<&String>| value.filter(|text| !text.is_empty()).cloned();
    let settings = SectionSettings {
        api_base: nonempty(case.globals.api_base.as_ref()),
        api_key: nonempty(case.globals.api_key.as_ref()).map(SecretString::from),
        headers: None,
        openrouter_key: nonempty(case.globals.openrouter_key.as_ref()).map(SecretString::from),
        edenai_api_base: None,
        edenai_api_key: None,
    };
    Ok((runtime, secrets, settings))
}

#[derive(Default)]
pub(super) struct Recorder {
    calls: Mutex<Vec<CompletionCall>>,
}

impl Recorder {
    pub(super) fn first(&self) -> Result<CompletionCall, Box<HelperError>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .cloned()
            .ok_or_else(|| super::input_failure(String::from("the chat arm called no handler")))
    }
}

impl ChatCompletionHandler for Recorder {
    type Reply = String;

    fn complete(&self, call: &CompletionCall) -> Result<Self::Reply, HandlerError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        Ok(String::from("reply"))
    }
}
