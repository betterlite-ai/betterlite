use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, SuccessHandlerDispatch,
};
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use crate::app::inference::success_logging::SuccessExit;
use crate::pass_through_lifecycle::handler::logging::call_log_snapshot;
use crate::state::ServerState;

type Logging = Arc<Mutex<LoggingState>>;

pub(crate) fn deferred(state: &Mutex<LoggingState>) -> bool {
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .deferred
        .defer_async_logging
}

// Dropping the provider future leaves an attempt's blocking failure callbacks running on the original state.
pub(crate) async fn after_cancel(
    exit: &SuccessExit,
    state: &Logging,
    server: &ServerState,
) -> Option<Logging> {
    let callbacks = Arc::clone(&exit.handler);
    let shared = Arc::clone(state);
    let redactor = Arc::clone(&server.redactor);
    let task = exit
        .tracker
        .spawn_blocking(move || snapshot(callbacks, &shared, &redactor));
    match task.await {
        Ok(logging) => logging,
        Err(error) => {
            tracing::error!(%error, "could not isolate the cancelled attempt's logging state");
            None
        }
    }
}

// The caller must own the state until it queues the dispatch or take this lock on a blocking thread.
pub(crate) fn snapshot(
    callbacks: Arc<OwnedSuccessHandler>,
    state: &Mutex<LoggingState>,
    redactor: &Redactor,
) -> Option<Logging> {
    let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
    let placeholder = logging_state(
        redactor,
        &held.call_type,
        &held.model,
        &held.litellm_call_id,
        &IndexMap::new(),
    )
    .ok()?;
    let object = StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging: mem::replace(&mut *held, placeholder),
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(SuccessHandlerDispatch { callbacks }),
    };
    let copied = call_log_snapshot(&object);
    let original = object
        .slot
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)?;
    *held = original.logging;
    copied.map(|copy| Arc::new(Mutex::new(copy)))
}
