use std::sync::{Arc, PoisonError};

use betterlite_logging::dynamic_callbacks::DynamicCallbackLists;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::handlers::dispatch_failure_handlers;
use betterlite_logging::logging_failure::{FailureCall, FailureRecord, FailureReport};
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch,
};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;

use crate::proxy_logging::failure_ports::dispatch::failure_deps;
use crate::proxy_logging::failure_ports::runtime::FailureRuntime;

// dispatch_failure_handlers(exception, traceback, prefer_async_handlers=True) over the proxy's one failure registry
pub struct RuntimeFailureDispatch {
    pub runtime: Arc<FailureRuntime>,
}

impl StreamFailureDispatch for RuntimeFailureDispatch {
    fn dispatch_failure(
        &self,
        logging_obj: Arc<StreamLoggingObject>,
        failure: &StreamFailure,
    ) -> StreamWork {
        let runtime = Arc::clone(&self.runtime);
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
        Box::pin(async move { dispatch(&runtime, &logging_obj, &report).await })
    }
}

// No lock is held across the callbacks' awaits, so the state leaves the slot for the dispatch and goes back after it
async fn dispatch(
    runtime: &FailureRuntime,
    logging_obj: &StreamLoggingObject,
    report: &FailureReport,
) {
    let taken = logging_obj
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(mut held) = taken else {
        tracing::warn!(
            "the stream's logging state was already taken by its success dispatch, so its failure callbacks did not run"
        );
        return;
    };
    let dynamic = DynamicCallbackLists::from(&held.logging.dynamic_callbacks);
    let callbacks = FailureCallbacks {
        registry: runtime.registry.as_ref(),
        dynamic: Some(&dynamic),
    };
    // a stream failure names no deployment, so no deployment listener runs
    let deps = failure_deps(runtime, &[]);
    let mut record = FailureRecord::default();
    let mut call = FailureCall {
        state: &mut held.logging,
        record: &mut record,
        context: &mut held.correlation,
    };
    dispatch_failure_handlers(&mut call, report, &callbacks, &deps, true).await;
    *logging_obj
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(held);
}
