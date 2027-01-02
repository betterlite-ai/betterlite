use std::mem;
use std::sync::atomic::AtomicBool;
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

use super::refusal::Refusal;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::success_logging::SuccessExit;
use crate::failure_hook::ports::FailureLogging;
use crate::pass_through_lifecycle::handler::logging::call_log_snapshot;
use crate::state::ServerState;

pub(super) type Logging = Arc<Mutex<LoggingState>>;

pub(crate) fn deferred(state: &Mutex<LoggingState>) -> bool {
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .deferred
        .defer_async_logging
}

pub(crate) struct RequestLog {
    pub(crate) state: Logging,
    pub(super) attempt: Option<Logging>,
}

impl From<Logging> for RequestLog {
    fn from(state: Logging) -> Self {
        Self {
            state,
            attempt: None,
        }
    }
}

impl RequestLog {
    pub(crate) fn failure_logging(&self, exit: &FailureExit) -> Arc<dyn FailureLogging> {
        let proxy = exit.logging(&self.state);
        match &self.attempt {
            None => proxy,
            Some(original) => Arc::new(Refusal {
                proxy,
                attempt: Arc::clone(original),
                claimed: AtomicBool::new(false),
            }),
        }
    }

    // The proxy needs its own details, but a queued attempt still claims failure on the original.
    pub(crate) async fn after_cancel(&mut self, exit: &SuccessExit, server: &ServerState) -> bool {
        let callbacks = Arc::clone(&exit.handler);
        let shared = Arc::clone(&self.state);
        let redactor = Arc::clone(&server.redactor);
        let task = exit
            .tracker
            .spawn_blocking(move || snapshot(callbacks, &shared, &redactor));
        match task.await {
            Ok(Some(copy)) => {
                self.attempt = Some(mem::replace(&mut self.state, copy));
                true
            }
            Ok(None) => false,
            Err(error) => {
                tracing::error!(%error, "could not isolate the cancelled attempt's logging state");
                false
            }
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
