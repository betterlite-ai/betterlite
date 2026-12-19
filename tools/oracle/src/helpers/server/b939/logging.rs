use std::time::Duration;

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

// the fixed logging state a route hands the processor; the compact pre-call port returns one per call
pub(crate) fn logging_state() -> Result<LoggingState, LoggingStateError> {
    let start_time =
        DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").map_err(|_source| {
            LoggingStateError::FieldType {
                field: "start_time",
            }
        })?;
    let redactor =
        Redactor::new(16).map_err(|_source| LoggingStateError::FieldType { field: "redactor" })?;
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        logging_init(start_time),
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
}

fn logging_init(start_time: DateTime<FixedOffset>) -> LoggingInit {
    LoggingInit {
        model: "fixture-model".to_owned(),
        call_type: "acompact_responses".to_owned(),
        start_time,
        litellm_call_id: "call-fixed".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some("trace-1".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}
