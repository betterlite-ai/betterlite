use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_vertex::model_policy::error::VertexAiError;

use super::http::internal_error;

pub(super) struct PartnerLogging {
    pub(super) state: LoggingState,
    pub(super) resources: LogResources,
}

pub(super) struct LogResources {
    redactor: Redactor,
    sink: DiscardLog,
}

impl PartnerLogging {
    pub(super) fn new(model: &str) -> Result<Self, VertexAiError> {
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(internal_error)?;
        let init = serde_json::from_value::<LoggingInit>(serde_json::json!({
            "model": model,
            "call_type": "completion",
            "start_time": "2026-01-01T00:00:00+00:00",
            "litellm_call_id": "vertex-partner",
            "function_id": "vertex-partner",
            "litellm_trace_id": "vertex-partner"
        }))
        .map_err(internal_error)?;
        let mut correlation = CorrelationContext::default();
        let state = LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut correlation,
                settings: CorrelationSettings::default(),
            },
            &redactor,
            || String::from("vertex-partner"),
            std::time::Duration::default,
        )
        .map_err(internal_error)?;
        Ok(Self {
            state,
            resources: LogResources {
                redactor,
                sink: DiscardLog,
            },
        })
    }
}

impl LogResources {
    pub(super) fn environment(&self) -> Result<PrePostEnv<'_>, VertexAiError> {
        Ok(PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.redactor,
            log: &self.sink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00")
                .map_err(internal_error)?,
        })
    }
}

struct DiscardLog;

impl LogSink for DiscardLog {
    fn emit(&self, _record: LogRecord) {}
}
