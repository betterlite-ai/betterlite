use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_stream_events::ResponsesStreamBaseState;
use betterlite_core::api::responses_stream_hooks::ResponsesStreamHooks;
use betterlite_core::api::responses_stream_hooks::cache::persist_cache;
use betterlite_core::api::responses_stream_hooks::events::nested_response_mut;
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

use crate::proxy_logging::deferred_stream::RequestParking;

pub(super) struct StreamLog {
    pub(super) request: RequestLog,
    pub(super) parking: Option<Arc<RequestParking>>,
}

// the iterator's logging_obj: the request's own state and the handlers B10346's exit carries
struct StreamSuccess {
    logging: Arc<Mutex<LoggingState>>,
    exit: SuccessExit,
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
        let state = self.logging.lock().unwrap_or_else(PoisonError::into_inner);
        state.parked.on_complete.is_some()
    }
}

// _log_completed_response at the billed terminal event; over chat the inner acompletion logs its assembled answer instead
pub(super) async fn log_terminal(
    log: &StreamLog,
    state: &mut ResponsesStreamBaseState,
    completed: ResponsesAPIStreamingResponse,
    rewritten: &BTreeMap<String, String>,
    redactor: &Redactor,
) {
    // The chat bridge emits response.completed for the caller. Only its inner chat call owns a cache write.
    if state.completed_response_logged || log.request.log_bridged() {
        state.completed_response_logged = true;
        return;
    }
    state.completed_response = Some(completed);
    let hooks = terminal_hooks(&log.request, redactor);
    state.persist_before_logging = false;
    if let Err(error) = persist_cache(&hooks, state, Dispatch::Spawned) {
        tracing::warn!(%error, "the completed response was not cached");
    }
    // The success log keeps the ID the caller saw, just as on an uncached stream.
    if let Some(response) = state
        .completed_response
        .as_mut()
        .and_then(nested_response_mut)
        && let Some(advertised) = rewritten.get(&response.id)
    {
        response.id.clone_from(advertised);
    }
    let mut callback = ResponsesStreamHookState::default();
    let details = IndexMap::new();
    let logged =
        log_completed_response(&hooks, state, &mut callback, &details, Dispatch::Spawned).await;
    if let Err(failure) = logged {
        tracing::warn!(%failure, "the stream's success log failed");
    }
    if let (Some(request), Some(parking), Some(success)) = (
        callback.deferred_stream_complete_args.take(),
        &log.parking,
        hooks.success,
    ) {
        parking.park(StreamLoggingJob {
            kind: StreamJobKind::Success,
            work: Box::pin(async move { success.dispatch_success_handlers(request).await }),
        });
    }
}

fn terminal_hooks<'hooks>(
    log: &RequestLog,
    redactor: &'hooks Redactor,
) -> ResponsesStreamHooks<'hooks> {
    let success = StreamSuccess {
        logging: Arc::clone(&log.state),
        exit: log.exit.clone(),
    };
    // the handler a stream miss left on the logging object writes the completed response; a replay carries none
    let write = log.cache.clone();
    ResponsesStreamHooks {
        cache: write
            .clone()
            .map(|cache| -> Arc<dyn ResponsesStreamCacheTarget> { cache }),
        cache_handler: write.map(|cache| -> Arc<dyn ResponsesStreamCacheHandler> { cache }),
        success: Some(Arc::new(success)),
        failure: None,
        metadata: None,
        success_hook: None,
        chunk_hooks: Vec::new(),
        clock: Arc::clone(&log.exit.handler.clock),
        redactor,
    }
}
