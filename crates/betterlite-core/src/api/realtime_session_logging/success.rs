use std::sync::{Arc, PoisonError};

use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::Inner;
use super::slot;
use crate::api::realtime_session_state::logging::SuccessWork;

// log_messages: the session transcript is the result, and the dispatch owns the state until it returns.
pub(super) fn work(inner: Arc<Inner>, messages: &[IndexMap<String, Json>]) -> SuccessWork {
    let result = Json::List(messages.iter().cloned().map(Json::Object).collect());
    Box::pin(async move {
        let taken = {
            let mut held = inner.slot.lock().unwrap_or_else(PoisonError::into_inner);
            held.state.take()
        };
        let Some(mut state) = taken else {
            tracing::warn!(
                "the realtime session's success log was skipped: a dispatch already holds the state"
            );
            return;
        };
        let request = SuccessRequest {
            result: SuccessResult::Other(result),
            start_time: None,
            end_time: None,
            cache_hit: None,
            prefer_async_handlers: true,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        inner
            .lifecycle
            .success(&mut state.logging, &mut state.correlation, &request)
            .await;
        slot::restore(&inner.slot, state);
    })
}
