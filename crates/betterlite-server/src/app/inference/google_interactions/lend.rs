use std::mem::replace;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use indexmap::IndexMap;

use crate::state::ServerState;

// the logging object an SDK call runs on: the request's own, lent for the call with a stand-in in its place, or a fresh one when the request has none
pub(crate) enum Lend<'slot> {
    Fresh(LoggingState),
    Slot {
        slot: &'slot Mutex<LoggingState>,
        stand_in: LoggingState,
    },
}

impl<'slot> Lend<'slot> {
    pub(super) fn lent(self) -> (LoggingState, Option<&'slot Mutex<LoggingState>>) {
        match self {
            Self::Fresh(state) => (state, None),
            Self::Slot { slot, stand_in } => {
                let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
                (replace(&mut *held, stand_in), Some(slot))
            }
        }
    }
}

// the object the call ends with goes back into the slot it was lent from
pub(super) fn give_back(slot: Option<&Mutex<LoggingState>>, state: LoggingState) {
    if let Some(held) = slot {
        *held.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }
}

// function_setup's logging object for a call whose kwargs carry none: the request's call id and litellm_metadata
pub(crate) fn fresh_logging(
    state: &ServerState,
    call_type: &str,
    args: &RequestMap,
) -> Result<LoggingState, ErrorClass> {
    let runtime = SdkRuntime {
        start: Instant::now(),
    };
    let mut litellm_params = IndexMap::new();
    if let Some(metadata) = args.get("litellm_metadata") {
        litellm_params.insert("metadata".to_owned(), metadata.clone());
    }
    let init = LoggingInit {
        model: text(args, "model").unwrap_or_default(),
        call_type: call_type.to_owned(),
        start_time: runtime.now(),
        litellm_call_id: text(args, "litellm_call_id").unwrap_or_else(|| runtime.next_call_id()),
        function_id: String::new(),
        messages: None,
        stream: Some(matches!(args.get("stream"), Some(Json::Bool(true)))),
        litellm_trace_id: text(args, "litellm_trace_id"),
        kwargs: args.clone(),
        litellm_params,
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
    LoggingState::new(
        init,
        setup,
        &state.executor.redactor,
        || runtime.next_call_id(),
        || runtime.monotonic(),
    )
    .map_err(|error| plain_error(&error.to_string()))
}

pub(crate) fn text(args: &RequestMap, key: &str) -> Option<String> {
    match args.get(key) {
        Some(Json::Text(value)) => Some(value.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
