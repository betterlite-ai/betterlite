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

use chrono::{DateTime, Utc};
use serde::Serialize;
use std::time::Duration;
use uuid::Uuid;

use super::http::{convert, internal_error};

pub(super) struct PartnerLogging {
    pub(super) state: LoggingState,
    pub(super) resources: LogResources,
}

pub(super) struct LogResources {
    redactor: Redactor,
    sink: DiscardLog,
}

#[derive(Serialize)]
struct LogInput<'model> {
    model: &'model str,
    call_type: &'static str,
    start_time: DateTime<Utc>,
    litellm_call_id: String,
    function_id: &'static str,
    litellm_trace_id: String,
}

impl PartnerLogging {
    pub(super) fn new(model: &str) -> Result<Self, VertexAiError> {
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(internal_error)?;
        let init: LoggingInit = convert(&LogInput {
            model,
            call_type: "completion",
            start_time: Utc::now(),
            litellm_call_id: Uuid::new_v4().to_string(),
            function_id: "vertex-partner",
            litellm_trace_id: Uuid::new_v4().to_string(),
        })?;
        let mut correlation = CorrelationContext::default();
        let state = LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut correlation,
                settings: CorrelationSettings::default(),
            },
            &redactor,
            || String::from("vertex-partner"),
            Duration::default,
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
    pub(super) fn environment(&self) -> PrePostEnv<'_> {
        PrePostEnv {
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
            now: Utc::now().fixed_offset(),
        }
    }
}

struct DiscardLog;

impl LogSink for DiscardLog {
    fn emit(&self, _record: LogRecord) {}
}
