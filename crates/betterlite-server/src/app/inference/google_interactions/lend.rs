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
    pub(crate) fn new(origin: Option<&'slot Mutex<LoggingState>>, stand_in: LoggingState) -> Self {
        match origin {
            Some(slot) => Self::Slot { slot, stand_in },
            None => Self::Fresh(stand_in),
        }
    }

    pub(super) fn lent(self) -> (LoggingState, Option<&'slot Mutex<LoggingState>>) {
        match self {
            Self::Fresh(state) => (state, None),
            Self::Slot { slot, mut stand_in } => {
                let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
                stand_in.litellm_params.clone_from(&held.litellm_params);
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
    let init = logging_init(args, call_type, &runtime);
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

fn logging_init(args: &RequestMap, call_type: &str, runtime: &SdkRuntime) -> LoggingInit {
    let mut litellm_params = IndexMap::new();
    if let Some(metadata) = args.get("litellm_metadata") {
        litellm_params.insert("metadata".to_owned(), metadata.clone());
    }
    let mut kwargs = RequestMap::new();
    if let Some(session) = args.get("litellm_session_id") {
        kwargs.insert("litellm_session_id".to_owned(), session.clone());
    }
    LoggingInit {
        model: text(args, "model").unwrap_or_default().to_owned(),
        call_type: call_type.to_owned(),
        start_time: runtime.now(),
        litellm_call_id: text(args, "litellm_call_id")
            .map_or_else(|| runtime.next_call_id(), str::to_owned),
        function_id: String::new(),
        messages: None,
        stream: Some(matches!(args.get("stream"), Some(Json::Bool(true)))),
        litellm_trace_id: text(args, "litellm_trace_id").map(str::to_owned),
        kwargs,
        litellm_params,
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

pub(crate) fn text<'args>(args: &'args RequestMap, key: &str) -> Option<&'args str> {
    let Some(Json::Text(value)) = args.get(key) else {
        return None;
    };
    Some(value.as_str())
}
