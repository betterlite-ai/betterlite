use std::sync::{Arc, Mutex, PoisonError};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::SuccessRequest;
use tokio::runtime::{Handle, TryCurrentError};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SuccessSpawnError {
    #[error("the success dispatch needs a running tokio runtime: {source}")]
    NoRuntime {
        #[source]
        source: TryCurrentError,
    },
}

// dispatch_success_handlers on the server's tracker; a std MutexGuard cannot cross the dispatch's awaits, so a blocking thread holds it while the dispatch runs
pub(crate) fn spawn_success_dispatch(
    handler: &Arc<OwnedSuccessHandler>,
    tracker: &TaskTracker,
    state: Arc<Mutex<LoggingState>>,
    request: SuccessRequest,
) -> Result<JoinHandle<()>, SuccessSpawnError> {
    let runtime =
        Handle::try_current().map_err(|source| SuccessSpawnError::NoRuntime { source })?;
    let owned = Arc::clone(handler);
    Ok(tracker.spawn_blocking(move || {
        let mut correlation = CorrelationContext::default();
        let mut locked = state.lock().unwrap_or_else(PoisonError::into_inner);
        let success = SuccessHandler::from(owned.as_ref());
        runtime.block_on(dispatch_success_handlers(
            &success,
            &mut locked,
            &mut correlation,
            &request,
        ));
    }))
}
