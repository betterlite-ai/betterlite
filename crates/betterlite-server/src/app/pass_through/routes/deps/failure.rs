use std::sync::{Arc, PoisonError};

use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch,
};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use tokio::runtime::Handle;

use crate::proxy_logging::failure_ports::dispatch::run_failure;
use crate::proxy_logging::failure_ports::runtime::FailureRuntime;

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

pub struct Restore {
    pub logging_obj: Arc<StreamLoggingObject>,
    pub held: Option<StreamLoggingState>,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let mut slot = self
            .logging_obj
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = self.held.take();
        }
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
    let mut restore = Restore {
        logging_obj,
        held: taken,
    };
    let tasks = runtime.executor.tasks.clone();
    let handlers = move || {
        if let Some(state) = restore.held.as_mut() {
            run_failure(&runtime, &mut state.logging, &report, Some(&handle));
        }
        drop(restore);
    };
    if let Err(stopped) = tasks.spawn_blocking(handlers).await {
        tracing::error!(error = %stopped, "the pass-through stream failure handlers stopped before they finished");
    }
}
