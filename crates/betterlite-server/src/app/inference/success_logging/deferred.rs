use std::sync::{Arc, Mutex};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::{SuccessError, SuccessRequest};
use futures_util::future::BoxFuture;

use super::SuccessExit;
use super::dispatch::{SuccessEntry, spawn_success_dispatch};
use crate::proxy_logging::deferred_stream::DeferredSuccess;

// A parked stream's success log runs the same dispatch as every stream success log, on the request's own state; a stream log never takes the full-reply claim
pub(crate) struct StreamSuccess {
    pub(crate) state: Arc<Mutex<LoggingState>>,
    pub(crate) exit: SuccessExit,
}

impl DeferredSuccess for StreamSuccess {
    fn dispatch_success_handlers(
        self: Arc<Self>,
        request: SuccessRequest,
    ) -> BoxFuture<'static, Result<(), SuccessError>> {
        let spawned = spawn_success_dispatch(
            &self.exit.handler,
            &self.exit.tracker,
            Arc::clone(&self.state),
            request,
            SuccessEntry::Dispatch,
        );
        Box::pin(async move {
            let task = spawned.map_err(|error| SuccessError::LoggedResult(error.to_string()))?;
            task.await
                .map_err(|error| SuccessError::LoggedResult(error.to_string()))
        })
    }
}

mod tests;
