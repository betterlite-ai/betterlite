use std::sync::{Arc, PoisonError};

use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch,
};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use tokio::runtime::Handle;

use crate::proxy_logging::failure_ports::dispatch::run_failure;
use crate::proxy_logging::failure_ports::runtime::FailureRuntime;

// dispatch_failure_handlers with prefer_async_handlers: the async failure handlers run on the stream's own state
pub struct StreamFailures {
    pub runtime: Arc<FailureRuntime>,
}

impl StreamFailureDispatch for StreamFailures {
    fn dispatch_failure(
        &self,
        logging_obj: Arc<StreamLoggingObject>,
        failure: &StreamFailure,
    ) -> StreamWork {
        let report = FailureReport {
            exception: Arc::new(failure_facts(
                failure.class(),
                failure.message().to_owned(),
                None,
            )),
            traceback: failure.traceback().to_owned(),
            start_time: None,
            end_time: None,
        };
        Box::pin(dispatch(Arc::clone(&self.runtime), logging_obj, report))
    }
}

// the handlers block on async callbacks, so the stream's state leaves its slot for them and no lock is held while they run
async fn dispatch(
    runtime: Arc<FailureRuntime>,
    logging_obj: Arc<StreamLoggingObject>,
    report: FailureReport,
) {
    let Ok(handle) = Handle::try_current() else {
        tracing::error!("the pass-through stream failure handlers need a running tokio runtime");
        return;
    };
    let taken = logging_obj
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(mut held) = taken else {
        return;
    };
    let tasks = runtime.executor.tasks.clone();
    let handlers = move || {
        run_failure(&runtime, &mut held.logging, &report, Some(&handle));
        held
    };
    match tasks.spawn_blocking(handlers).await {
        Ok(finished) => {
            let mut slot = logging_obj
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // a state another owner put back meanwhile stays
            if slot.is_none() {
                *slot = Some(finished);
            }
        }
        Err(stopped) => {
            tracing::error!(error = %stopped, "the pass-through stream failure handlers stopped before they finished");
        }
    }
}
