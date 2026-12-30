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

// the handlers await while they hold the object's std lock, so a blocking thread holds it and drives them
async fn dispatch(
    runtime: Arc<FailureRuntime>,
    logging_obj: Arc<StreamLoggingObject>,
    report: FailureReport,
) {
    let handle = match Handle::try_current() {
        Ok(current) => current,
        Err(missing) => {
            tracing::error!(error = %missing, "the pass-through stream failure handlers need a running tokio runtime");
            return;
        }
    };
    let tasks = runtime.executor.tasks.clone();
    let dispatched = tasks.spawn_blocking(move || {
        let mut slot = logging_obj
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = slot.as_mut() {
            run_failure(&runtime, &mut held.logging, &report, Some(&handle));
        }
    });
    if let Err(stopped) = dispatched.await {
        tracing::error!(error = %stopped, "the pass-through stream failure handlers stopped before they finished");
    }
}
