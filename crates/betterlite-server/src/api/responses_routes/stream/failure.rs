use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_stream_driver::fallback::context;
use betterlite_core::api::responses_stream_events::ResponsesStreamBaseState;
use betterlite_core::api::responses_stream_hooks::ResponsesStreamHooks;
use betterlite_core::api::responses_stream_hooks::failure::{
    await_pending_logging, handle_failure,
};
use betterlite_core::api::responses_stream_hooks::ports::{
    FailureDelivery, PortFailure, ResponsesStreamFailureTarget,
};
use betterlite_core::api::responses_stream_hooks::state::ResponsesStreamHookState;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::class_name;

use crate::api::responses_routes::answer::RequestLog;
use crate::proxy_logging::failure_ports::dispatch::run_failure;
use crate::proxy_logging::failure_ports::logging::ProxyFailureLogging;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};

// the iterator's logging_obj for a failure: the request's own state over B10353's failure runtime
struct StreamFailureLog(ProxyFailureLogging);

#[async_trait]
impl ResponsesStreamFailureTarget for StreamFailureLog {
    async fn async_failure_handler(&self, delivery: &FailureDelivery) -> Result<(), PortFailure> {
        self.0.async_report(report(delivery)).await;
        Ok(())
    }

    fn failure_handler(&self, delivery: &FailureDelivery) -> Result<(), PortFailure> {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        run_failure(&self.0.runtime, &mut state, &report(delivery), None);
        drop(state);
        Ok(())
    }
}

// what the handlers log: the exception's LiteLLM class and text, and the stream's own start and failure times
fn report(delivery: &FailureDelivery) -> FailureReport {
    let exception = &delivery.exception;
    let status = exception.metadata().status_code;
    let facts = failure_facts(
        class_name(exception),
        class_message(exception),
        Some(status),
    );
    FailureReport {
        exception: Arc::new(facts),
        traceback: delivery.traceback_exception.clone(),
        start_time: Some(delivery.start_time),
        end_time: Some(delivery.end_time),
    }
}

pub(super) async fn logged_failure(
    log: &RequestLog,
    state: &mut ResponsesStreamBaseState,
    message: String,
    redactor: &Redactor,
) -> StreamFailure {
    let held = log.attempts.state.lock().await.failure.take();
    if let Some(failure) = held {
        return failure;
    }
    log_failure(log, state, &message, redactor).await;
    StreamFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Null,
        status_code: Some(500),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

// _handle_failure when the stream breaks or ends before its terminal event: the failure handlers run once on the request's state, async first
async fn log_failure(
    log: &RequestLog,
    state: &mut ResponsesStreamBaseState,
    message: &str,
    redactor: &Redactor,
) {
    let target = StreamFailureLog(ProxyFailureLogging {
        state: Arc::clone(&log.state),
        runtime: Arc::clone(&log.failure.runtime),
    });
    let hooks = ResponsesStreamHooks {
        cache: None,
        cache_handler: None,
        success: None,
        failure: Some(Arc::new(target)),
        metadata: None,
        success_hook: None,
        chunk_hooks: Vec::new(),
        clock: Arc::clone(&log.exit.handler.clock),
        redactor,
    };
    let exception = ErrorClass::ApiConnection(Box::new(context(message.to_owned(), state)));
    let mut callback = ResponsesStreamHookState::default();
    handle_failure(&hooks, state, &mut callback, &exception).await;
    // the spawned handlers finish before the error frame goes out, so the client sees the failure only once it is logged
    await_pending_logging(&mut callback).await;
}
