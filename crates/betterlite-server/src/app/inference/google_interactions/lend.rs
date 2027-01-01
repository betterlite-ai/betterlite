use std::mem::replace;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::{
    LoggingInit, LoggingState,
    correlation::{CorrelationContext, CorrelationSettings, CorrelationSetup},
    types::{CallbackPolicy, DynamicCallbacks, RequestLoggingFlags},
};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use indexmap::IndexMap;

use crate::state::ServerState;

pub(crate) enum Lend<'slot> {
    Fresh(LoggingState),
    Slot {
        slot: &'slot Mutex<LoggingState>,
        stand_in: LoggingState,
    },
}

impl<'slot> Lend<'slot> {
    pub(crate) fn new(slot: Option<&'slot Mutex<LoggingState>>, stand_in: LoggingState) -> Self {
        match slot {
            Some(held) => Self::Slot {
                slot: held,
                stand_in,
            },
            None => Self::Fresh(stand_in),
        }
    }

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

pub(super) fn give_back(slot: Option<&Mutex<LoggingState>>, state: LoggingState) {
    if let Some(held) = slot {
        *held.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }
}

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
    let Some(Json::Text(value)) = args.get(key) else {
        return None;
    };
    Some(value.clone())
}
