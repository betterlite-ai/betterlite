use std::time::Duration;

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::Utc;
use indexmap::IndexMap;
use uuid::Uuid;

// LiteLLM's logging object, built before the provider runs so update_from_kwargs sees the call's kwargs
#[cfg_attr(test, mutants::skip)]
pub fn logging_state(
    redactor: &Redactor,
    call_type: &str,
    model: &str,
    call_id: &str,
    kwargs: &IndexMap<String, Json>,
) -> Result<LoggingState, LoggingStateError> {
    let init = LoggingInit {
        model: model.to_owned(),
        call_type: call_type.to_owned(),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: call_id.to_owned(),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: kwargs.clone(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        redactor,
        || Uuid::new_v4().to_string(),
        Duration::default,
    )
}
