use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::hosted_platform_keys::Settings as SectionSettings;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_provider::hosted_platform_dispatch::call::CompletionCall;
use betterlite_provider::hosted_platform_dispatch::credentials::resolve;
use betterlite_provider::hosted_platform_dispatch::handler::{ChatCompletionHandler, HandlerError};
use betterlite_provider::provider::credentials::{Passed, Purpose, Resolved};
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::DateTime;
use secrecy::SecretString;
use tokio::runtime::Runtime;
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

// the section values a loader builds from litellm_settings
pub(super) fn section_settings(case: &Case) -> SectionSettings {
    let globals = &case.globals;
    let text = |value: Option<&String>| value.filter(|given| !given.is_empty()).cloned();
    let secret = |value: Option<&String>| text(value).map(SecretString::from);
    SectionSettings {
        api_base: text(globals.api_base.as_ref()),
        api_key: secret(globals.api_key.as_ref()),
        headers: None,
        groq_key: secret(globals.groq_key.as_ref()),
        cloudflare_api_key: secret(globals.cloudflare_api_key.as_ref()),
    }
}

// the credential step the gateway runs before the arm, over the case's environment as an environment-only reader
pub(super) fn credentials(
    runtime: &Runtime,
    case: &Case,
    purpose: Purpose,
    passed: Passed<'_>,
    settings: &SectionSettings,
) -> Result<Resolved, Box<HelperError>> {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment(case))),
    };
    runtime
        .block_on(resolve(
            case.provider.platform(),
            purpose,
            passed,
            settings,
            &secrets,
        ))
        .map_err(|error| super::input_failure(error.to_string()))
}

pub(super) struct Recorder {
    calls: Mutex<Vec<CompletionCall>>,
    failure: Option<u16>,
}

impl Recorder {
    pub(super) fn for_case(case: &Case) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            failure: case
                .answer
                .as_ref()
                .map(|answer| answer.status)
                .filter(|status| !(200..300).contains(status)),
        }
    }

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
        self.failure.map_or_else(
            || Ok(String::from("reply")),
            |status_code| Err(HandlerError::Upstream { status_code }),
        )
    }
}
