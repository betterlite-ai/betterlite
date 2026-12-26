#![cfg(test)]

use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use indexmap::IndexMap;

use super::{ParkedArgs, StreamCompletion};
use crate::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use crate::logging_state::types::{CallbackPolicy, DynamicCallbacks, RequestLoggingFlags};
use crate::logging_state::{LoggingInit, LoggingState};
use crate::passthrough_stream_lifecycle::ports::StreamWork;

struct Armed;

impl StreamCompletion for Armed {
    fn complete(&self, _args: ParkedArgs) -> StreamWork {
        Box::pin(ready(()))
    }
}

fn streamed_state() -> LoggingState {
    let init = LoggingInit {
        model: "gpt-4o".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .expect("the start time"),
        litellm_call_id: "call-parked".to_owned(),
        function_id: "fn-parked".to_owned(),
        messages: None,
        stream: Some(true),
        litellm_trace_id: Some("trace-parked".to_owned()),
        kwargs: IndexMap::new(),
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
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor"),
        || "trace-generated".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state")
}

fn assembled_response() -> Json {
    Json::Object(IndexMap::from([(
        "object".to_owned(),
        Json::Text("chat.completion".to_owned()),
    )]))
}

#[test]
fn parked_state_starts_empty() {
    let state = streamed_state();
    assert!(state.parked.on_complete.is_none());
    assert!(state.parked.assembled.is_none());
}

#[test]
fn parked_args_need_an_armed_completion() {
    let mut state = streamed_state();
    assert!(!state.park_assembled(assembled_response(), Some(false)));
    assert!(state.parked.assembled.is_none());
}

#[test]
fn parked_args_wait_for_the_armed_completion() {
    let mut state = streamed_state();
    let armed: Arc<dyn StreamCompletion> = Arc::new(Armed);
    state.parked.on_complete = Some(armed);
    assert!(state.park_assembled(assembled_response(), Some(true)));
    let parked = state.parked.assembled.expect("the parked args");
    assert_eq!(parked.response, assembled_response());
    assert_eq!(parked.cache_hit, Some(true));
    assert!(state.parked.on_complete.is_some());
}
