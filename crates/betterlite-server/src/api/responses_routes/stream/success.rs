use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_stream_events::ResponsesStreamBaseState;
use betterlite_core::api::responses_stream_hooks::ResponsesStreamHooks;
use betterlite_core::api::responses_stream_hooks::logging::log_completed_response;
use betterlite_core::api::responses_stream_hooks::ports::{
    Dispatch, ResponsesStreamCacheHandler, ResponsesStreamCacheTarget, ResponsesStreamSuccessTarget,
};
use betterlite_core::api::responses_stream_hooks::state::ResponsesStreamHookState;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::handler::{SuccessHandler, success_handler};
use betterlite_logging::logging_success::types::SuccessRequest;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging as _, StreamJobKind, StreamLoggingJob,
};
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use crate::api::responses_routes::answer::RequestLog;
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::dispatch::{SuccessEntry, spawn_success_dispatch};
use crate::proxy_logging::deferred_stream::arming::armed_slot;

// the iterator's logging_obj: the request's own state, the handlers B10346's exit carries, and whether post-call guardrails armed its log
struct StreamSuccess {
    logging: Arc<Mutex<LoggingState>>,
    exit: SuccessExit,
    armed: bool,
}

impl StreamSuccess {
    async fn run(&self, request: SuccessRequest, entry: SuccessEntry) {
        let state = Arc::clone(&self.logging);
        let spawned = spawn_success_dispatch(
            &self.exit.handler,
            &self.exit.tracker,
            state,
            request,
            entry,
        );
        match spawned {
            Ok(task) => {
                if let Err(error) = task.await {
                    tracing::error!(%error, "the stream's success log stopped");
                }
            }
            Err(error) => tracing::error!(%error, "the stream's success log was not queued"),
        }
    }
}

#[async_trait]
impl ResponsesStreamSuccessTarget for StreamSuccess {
    async fn dispatch_success_handlers(&self, request: SuccessRequest) {
        self.run(request, SuccessEntry::Dispatch).await;
    }

    async fn async_success_handler(&self, request: &SuccessRequest) {
        self.run(request.clone(), SuccessEntry::AsyncHandler).await;
    }

    fn success_handler(&self, request: &SuccessRequest) {
        let handler = SuccessHandler::from(self.exit.handler.as_ref());
        let mut correlation = CorrelationContext::default();
        let mut state = self.logging.lock().unwrap_or_else(PoisonError::into_inner);
        success_handler(&handler, &mut state, &mut correlation, request);
    }

    // the post-call guardrails arm the request's state before it streams, and an armed log waits for them
    fn deferred_armed(&self) -> bool {
        self.armed
    }
}

// _log_completed_response at the billed terminal event; over chat the inner acompletion logs its assembled answer instead
pub(in crate::api::responses_routes) async fn log_terminal(
    log: &RequestLog,
    state: &mut ResponsesStreamBaseState,
    completed: ResponsesAPIStreamingResponse,
    redactor: &Redactor,
) {
    if log.log_bridged() {
        state.completed_response_logged = true;
        return;
    }
    state.completed_response = Some(completed);
    let slot = armed_slot(&log.state);
    let success = Arc::new(StreamSuccess {
        logging: Arc::clone(&log.state),
        exit: log.exit.clone(),
        armed: slot.is_some(),
    });
    let hooks = terminal_hooks(log, Arc::clone(&success), redactor);
    let mut callback = ResponsesStreamHookState::default();
    let details = IndexMap::new();
    let logged =
        log_completed_response(&hooks, state, &mut callback, &details, Dispatch::Spawned).await;
    if let Err(failure) = logged {
        tracing::warn!(%failure, "the stream's success log failed");
    }
    // LiteLLM's _deferred_stream_complete_args: the dispatch waits in the request's Job slot until the stream hooks fire it
    if let Some(slot) = slot
        && let Some(request) = callback.deferred_stream_complete_args.take()
    {
        slot.park(StreamLoggingJob {
            kind: StreamJobKind::Success,
            work: Box::pin(async move { success.dispatch_success_handlers(request).await }),
        });
    }
}

// the hooks over the request's success port; the handler a stream miss left on the logging object writes the completed response, a replay carries none
fn terminal_hooks<'run>(
    log: &RequestLog,
    success: Arc<StreamSuccess>,
    redactor: &'run Redactor,
) -> ResponsesStreamHooks<'run> {
    let write = log.cache.clone();
    ResponsesStreamHooks {
        cache: write
            .clone()
            .map(|cache| -> Arc<dyn ResponsesStreamCacheTarget> { cache }),
        cache_handler: write.map(|cache| -> Arc<dyn ResponsesStreamCacheHandler> { cache }),
        success: Some(success),
        failure: None,
        metadata: None,
        success_hook: None,
        chunk_hooks: Vec::new(),
        clock: Arc::clone(&log.exit.handler.clock),
        redactor,
    }
}
