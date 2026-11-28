use std::sync::{Arc, PoisonError};

use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::{FailureCall, FailureRecord, FailureReport};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;

use super::Inner;
use super::slot;
use crate::api::realtime_backend_relay::source::BackendRefusal;
use crate::api::realtime_session_state::logging::SuccessWork;

// websockets' OK_CLOSE_CODES: only these make the ConnectionClosed a ConnectionClosedOK.
const OK_CLOSE_CODES: [u16; 3] = [1000, 1001, 1005];

// log_backend_refusal: the refusal becomes the exception LiteLLM reads off the closed websocket.
pub(super) fn work(
    inner: Arc<Inner>,
    refusal: &BackendRefusal,
    prefer_async_handlers: bool,
) -> SuccessWork {
    let report = report_for(refusal);
    Box::pin(async move {
        let taken = {
            let mut held = inner.slot.lock().unwrap_or_else(PoisonError::into_inner);
            held.state.take()
        };
        let Some(mut state) = taken else {
            tracing::warn!(
                "the realtime session's failure log was skipped: a dispatch already holds the state"
            );
            return;
        };
        let dynamic = DynamicCallbackLists::from(&state.logging.dynamic_callbacks);
        let callbacks = FailureCallbacks {
            registry: inner.registry.as_ref(),
            dynamic: Some(&dynamic),
        };
        let mut record = FailureRecord::default();
        let mut call = FailureCall {
            state: &mut state.logging,
            record: &mut record,
            context: &mut state.correlation,
        };
        inner
            .lifecycle
            .failure(&mut call, &report, &callbacks, prefer_async_handlers)
            .await;
        slot::restore(&inner.slot, state);
    })
}

fn report_for(refusal: &BackendRefusal) -> FailureReport {
    FailureReport {
        exception: Arc::new(refusal_facts(refusal)),
        traceback: String::new(),
        start_time: None,
        end_time: None,
    }
}

fn refusal_facts(refusal: &BackendRefusal) -> ExceptionFacts {
    ExceptionFacts {
        class_name: class_name(refusal.code).to_owned(),
        class: None,
        message: Some(refusal.message.clone()),
        code: Some(refusal.code.to_string()),
        status_code: None,
        response_status_code: None,
        llm_provider: None,
        category: None,
        rate_limit_type: None,
        budget_entity_type: None,
        budget_entity_id: None,
        budget_limit: None,
        budget_spend: None,
        proxy_type: None,
        headers: None,
        response_headers: None,
        litellm_response_headers: None,
        traceback_lines: Vec::new(),
    }
}

fn class_name(code: u16) -> &'static str {
    if OK_CLOSE_CODES.contains(&code) {
        "ConnectionClosedOK"
    } else {
        "ConnectionClosedError"
    }
}
