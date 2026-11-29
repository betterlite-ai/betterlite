use std::time::Duration;

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use uuid::Uuid;

use super::session::Session;
use super::setup::{UNKNOWN_USER, WEBSOCKET_FUNCTION_ID, WEBSOCKET_MESSAGE};
use crate::failure_hook::lift::PASS_THROUGH_CALL_TYPE;
use crate::pass_through_lifecycle::request_prep::errors::{LoggingFailure, PassThroughError};

// LiteLLM hands the success handler the same Logging object the relay filled, so its state is copied field by field
struct CallLogSnapshot {
    model: String,
    call_type: String,
    start_time: DateTime<FixedOffset>,
    litellm_call_id: String,
    function_id: String,
    messages: Option<Messages>,
    stream: Option<bool>,
    litellm_params: IndexMap<String, Json>,
    user: Option<String>,
    optional_params: IndexMap<String, Json>,
    custom_llm_provider: Option<String>,
    details: IndexMap<String, Json>,
}

pub(super) fn new_call_log(session: &Session) -> Result<LoggingState, PassThroughError> {
    let snapshot = session.logging.object.read(&mut snapshot_of);
    build_call_log(snapshot.unwrap_or_else(|| session_snapshot(session)))
}

fn snapshot_of(state: &LoggingState) -> CallLogSnapshot {
    CallLogSnapshot {
        model: state.model.clone(),
        call_type: state.call_type.clone(),
        start_time: state.start_time,
        litellm_call_id: state.litellm_call_id.clone(),
        function_id: state.function_id.clone(),
        messages: state.messages.clone().map(Messages::Values),
        stream: state.stream,
        litellm_params: state.litellm_params.clone(),
        user: state.user.clone(),
        optional_params: state.optional_params.clone(),
        custom_llm_provider: state.custom_llm_provider.clone(),
        details: state.model_call_details.clone(),
    }
}

fn build_call_log(snapshot: CallLogSnapshot) -> Result<LoggingState, PassThroughError> {
    let mut call_log = fresh_call_log(&snapshot)?;
    call_log.user = snapshot.user;
    call_log.optional_params = snapshot.optional_params;
    call_log.custom_llm_provider = snapshot.custom_llm_provider;
    call_log.model_call_details = snapshot.details;
    Ok(call_log)
}

fn fresh_call_log(snapshot: &CallLogSnapshot) -> Result<LoggingState, PassThroughError> {
    let init = LoggingInit {
        model: snapshot.model.clone(),
        call_type: snapshot.call_type.clone(),
        start_time: snapshot.start_time,
        litellm_call_id: snapshot.litellm_call_id.clone(),
        function_id: snapshot.function_id.clone(),
        messages: snapshot.messages.clone(),
        stream: snapshot.stream,
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: snapshot.litellm_params.clone(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor =
        Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(|source| PassThroughError::Logging {
            source: LoggingFailure::Redactor { source },
        })?;
    LoggingState::new(
        init,
        setup,
        &redactor,
        || Uuid::new_v4().to_string(),
        || Duration::ZERO,
    )
    .map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::State { source },
    })
}

// the state cannot be taken at this point, so a missing one falls back to what the session itself recorded
fn session_snapshot(session: &Session) -> CallLogSnapshot {
    CallLogSnapshot {
        model: session.model.clone(),
        call_type: PASS_THROUGH_CALL_TYPE.to_owned(),
        start_time: session.start_time,
        litellm_call_id: session.call_id.clone(),
        function_id: WEBSOCKET_FUNCTION_ID.to_owned(),
        messages: Some(Messages::Text(WEBSOCKET_MESSAGE.to_owned())),
        stream: Some(true),
        litellm_params: session.kwargs.litellm_params.clone(),
        user: Some(UNKNOWN_USER.to_owned()),
        optional_params: IndexMap::new(),
        custom_llm_provider: None,
        details: IndexMap::new(),
    }
}
