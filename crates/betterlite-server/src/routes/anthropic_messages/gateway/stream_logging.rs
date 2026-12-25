use std::convert::Infallible;
use std::mem::{replace, take};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_stream_logging::seams::{
    ChunkProcessorCall, LoggingFuture, ReportedFailure, RouteStreamingLogging, StreamSeams,
};
use betterlite_core::api::messages_stream_logging::slots::StreamSlots;
use betterlite_core::api::messages_stream_logging::{Logged, MessagesStreamLogging, StreamDeps};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_state::events::update_completion_start_time;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging, StreamJobKind, StreamLoggingJob,
};
use betterlite_logging::passthrough_stream_logging::build::StreamLoggingInput;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, SuccessHandlerDispatch,
};
use betterlite_logging::passthrough_stream_logging::router::StreamLoggingRouter;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use super::host;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::state::shared::Shared;

mod tests;

// what every native stream logs with; B8640 fills the server's pass-through runtime at startup, so each stream reads it
pub(crate) struct NativeStreams {
    pub(crate) shared: Arc<Shared>,
    pub(crate) callbacks: Arc<OwnedSuccessHandler>,
    pub(crate) redactor: Arc<Redactor>,
}

impl NativeStreams {
    // BaseAnthropicMessagesStreamingIterator wraps every native stream; a reply, or a server without the runtime, passes through
    pub(super) fn logged(
        &self,
        answered: MessagesEntryResult,
        request: &Arc<Mutex<LoggingState>>,
    ) -> MessagesEntryResult {
        let inner = match answered {
            MessagesEntryResult::Stream(stream) => stream,
            MessagesEntryResult::Response(_) | MessagesEntryResult::None => return answered,
        };
        let Some(runtime) = self.shared.pass_through_logging.get() else {
            return MessagesEntryResult::Stream(inner);
        };
        let slots = Arc::new(StreamSlots::default());
        MessagesEntryResult::Stream(Box::new(LoggedStream {
            inner,
            logging: self.stream_logging(runtime, request, &slots),
            slots,
            request: Arc::clone(request),
            clock: Arc::clone(&runtime.clock),
            chunks: Vec::new(),
            ended: false,
        }))
    }

    // one stream's iterator: fresh slots and a logging object of its own over the runtime's worker, clock and handler
    fn stream_logging(
        &self,
        runtime: &PassThroughRuntime,
        request: &Arc<Mutex<LoggingState>>,
        slots: &Arc<StreamSlots>,
    ) -> MessagesStreamLogging<GatewayStreamSeams> {
        let deps = StreamDeps {
            seams: Arc::new(GatewayStreamSeams {
                router: Arc::clone(&runtime.streaming.router),
                request: Arc::clone(request),
                redactor: Arc::clone(&self.redactor),
            }),
            worker: Arc::clone(&runtime.messages_worker),
            slots: Arc::clone(slots),
            clock: Arc::clone(&runtime.clock),
            success_handler: Arc::clone(&runtime.passthrough),
        };
        let logging_obj = Arc::new(StreamLoggingObject {
            slot: Mutex::new(None),
            dispatch: Arc::new(SuccessHandlerDispatch {
                callbacks: Arc::clone(&self.callbacks),
            }),
        });
        MessagesStreamLogging::new(deps, logging_obj, sent_body(request))
    }
}

// LiteLLM hands the iterator the body it sent upstream; a call that recorded none logs an empty one
fn sent_body(request: &Mutex<LoggingState>) -> IndexMap<String, Json> {
    let state = request.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(sent) = state.upstream_request.as_ref() else {
        return IndexMap::new();
    };
    match serde_json::from_slice::<Json>(&sent.body) {
        Ok(Json::Object(body)) => body,
        Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            tracing::warn!("the messages stream logs an empty body: the sent one is no object");
            IndexMap::new()
        }
        Err(error) => {
            tracing::warn!(%error, "the messages stream logs an empty body: the sent one is no JSON");
            IndexMap::new()
        }
    }
}

// B3608's router over the request's own state, moved into the logging object only when the log runs
struct GatewayStreamSeams {
    router: Arc<StreamLoggingRouter>,
    request: Arc<Mutex<LoggingState>>,
    redactor: Arc<Redactor>,
}

impl StreamSeams for GatewayStreamSeams {
    type Response = Infallible;
    type Stream = Infallible;

    fn route_streaming_logging(
        &self,
        call: RouteStreamingLogging,
    ) -> Result<LoggingFuture, ReportedFailure> {
        let placeholder = host::logging_state(&self.redactor, call.end_time).map_err(|error| {
            ReportedFailure {
                kind: "LoggingStateError".to_owned(),
                message: error.to_string(),
            }
        })?;
        let router = Arc::clone(&self.router);
        let request = Arc::clone(&self.request);
        Ok(Box::pin(async move {
            // the stream's injector and a parked log's guardrails write the state until here, so it moves only now
            let logging = replace(
                &mut *request.lock().unwrap_or_else(PoisonError::into_inner),
                placeholder,
            );
            *call
                .logging_obj
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(StreamLoggingState {
                logging,
                correlation: CorrelationContext::default(),
            });
            let input = StreamLoggingInput {
                providers: Arc::clone(&router.providers),
                logging_obj: call.logging_obj,
                passthrough: call.success_handler,
                url_route: call.url_route.to_owned(),
                request_body: Some(Json::Object(call.request_body)),
                endpoint_type: call.endpoint_type,
                start_time: call.start_time,
                end_time: call.end_time,
                raw_bytes: call.raw_bytes,
                model: None,
            };
            router.route_streaming_logging_to_handler(input).await;
            Ok(())
        }))
    }

    // the gateway relays its own stream, so no chunk processor is ever asked for
    fn chunk_processor(&self, call: ChunkProcessorCall<Infallible>) -> Infallible {
        match call.response {}
    }
}

// the upstream bytes as received, before any translation, since the pass-through handler parses Anthropic SSE
struct LoggedStream {
    inner: Box<dyn MessagesExecuteStream>,
    logging: MessagesStreamLogging<GatewayStreamSeams>,
    // the iterator's own slots, where an armed end of stream leaves its log for the request's Job slot
    slots: Arc<StreamSlots>,
    request: Arc<Mutex<LoggingState>>,
    clock: Arc<dyn SuccessClock>,
    chunks: Vec<Vec<u8>>,
    ended: bool,
}

#[async_trait]
impl MessagesExecuteStream for LoggedStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        let next = self.inner.next_chunk().await;
        if self.ended {
            return next;
        }
        match &next {
            Ok(Some(bytes)) => self.collect(bytes),
            Ok(None) => self.finish(),
            // an upstream error logs no success, and the dropped body bills nothing after it
            Err(_) => self.ended = true,
        }
        next
    }
}

impl LoggedStream {
    // the logging object's slot stays empty until the log runs, so the first chunk's time goes on the request's state
    fn collect(&mut self, bytes: &[u8]) {
        if self.chunks.is_empty() {
            let mut state = self.request.lock().unwrap_or_else(PoisonError::into_inner);
            update_completion_start_time(&mut state, self.clock.now());
        }
        self.chunks.push(bytes.to_vec());
    }

    // with post-call guardrails armed, the log waits until the stream hooks fire it after the end-of-stream guardrails
    fn finish(&mut self) {
        self.ended = true;
        let armed = armed_slot(&self.request);
        if armed.is_some() {
            let mut fields = self
                .slots
                .fields
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            fields.deferred_callback = Some(Box::new(parked_unchanged));
        }
        let logged = self
            .logging
            .handle_streaming_logging(take(&mut self.chunks), false);
        match logged {
            Ok(Logged::Parked) => {
                if let Some(slot) = armed {
                    self.park(slot.as_ref());
                }
            }
            Ok(Logged::Enqueued(_)) => {}
            Err(failure) => tracing::warn!(%failure, "the messages stream was not logged"),
        }
    }

    // LiteLLM's _deferred_stream_complete_args: the parked coroutine moves to the request's Job slot as one success Job
    fn park(&self, slot: &dyn DeferredStreamLogging) {
        let Some((callback, parked)) = self.slots.take_pending() else {
            return;
        };
        let logging = callback(parked);
        slot.park(StreamLoggingJob {
            kind: StreamJobKind::Success,
            work: Box::pin(async move {
                if let Err(failure) = logging.await {
                    tracing::warn!(%failure, "the deferred messages stream log failed");
                }
            }),
        });
    }
}

// a client that leaves before the end is still billed once from what it got
impl Drop for LoggedStream {
    fn drop(&mut self) {
        if !self.ended {
            let _logged = self
                .logging
                .bill_collected_chunks(take(&mut self.chunks), true);
        }
    }
}

// the request's Job slot when post-call guardrails armed its completion; without one the stream logs at its end
fn armed_slot(request: &Mutex<LoggingState>) -> Option<Arc<dyn DeferredStreamLogging>> {
    let state = request.lock().unwrap_or_else(PoisonError::into_inner);
    state.parked.on_complete.as_ref()?;
    let slot = state.parked.job_slot.as_ref().and_then(Weak::upgrade);
    drop(state);
    slot
}

// _on_deferred_stream_complete's native shape answers the one parked logging coroutine as it is
fn parked_unchanged(parked: Vec<LoggingFuture>) -> LoggingFuture {
    Box::pin(async move {
        for logging in parked {
            logging.await?;
        }
        Ok(())
    })
}
