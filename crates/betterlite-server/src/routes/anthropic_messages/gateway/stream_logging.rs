use std::convert::Infallible;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_stream::retention::RetentionBudget;
use betterlite_core::api::messages_stream_logging::seams::{
    ChunkProcessorCall, LoggingFuture, ReportedFailure, RouteStreamingLogging, StreamSeams,
};
use betterlite_core::api::messages_stream_logging::slots::StreamSlots;
use betterlite_core::api::messages_stream_logging::{MessagesStreamLogging, StreamDeps};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_state::events::update_completion_start_time;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;
use betterlite_logging::passthrough_stream_logging::build::StreamLoggingInput;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
    SuccessHandlerDispatch,
};
use betterlite_logging::passthrough_stream_logging::types::{
    CollectedChunksCall, CollectedChunksHandler, HandlerError, HandlerOutcome,
    ProviderChunkHandlers,
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::host::logging_state;
use super::port::NativeRequest;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::state::shared::Shared;

pub(crate) mod replay;
mod tests;

// One native stream's seams: the request's own state reaches the log only when the logging work runs.
pub(super) struct GatewayStreamSeams {
    runtime: Arc<PassThroughRuntime>,
    state: Arc<Mutex<LoggingState>>,
    redactor: Arc<Redactor>,
    // the core stamps its first-chunk time on the object's slot, which stays empty until the swap
    first_chunk: Mutex<Option<DateTime<FixedOffset>>>,
    // the router hands every result on as Other, so the stream keeps whether the handler assembled a ModelResponse
    assembled: Arc<AtomicBool>,
}

struct AssembledChunks {
    inner: Arc<dyn CollectedChunksHandler>,
    assembled: Arc<AtomicBool>,
}

impl CollectedChunksHandler for AssembledChunks {
    fn handle(&self, call: &CollectedChunksCall<'_>) -> Result<HandlerOutcome, HandlerError> {
        let outcome = self.inner.handle(call)?;
        let assembled = matches!(outcome.result, Some(PassThroughResponse::ModelResponse(_)));
        self.assembled.store(assembled, Ordering::Release);
        Ok(outcome)
    }
}

// LiteLLM logs the assembled ModelResponse as it is (litellm_logging.py L4206-L4207), so it reaches the handlers as a chat result
struct MessagesSuccessDispatch {
    inner: SuccessHandlerDispatch,
    assembled: Arc<AtomicBool>,
}

#[async_trait]
impl StreamSuccessDispatch for MessagesSuccessDispatch {
    async fn dispatch_success(&self, mut call: StreamSuccessCall<'_>) {
        if self.assembled.load(Ordering::Acquire)
            && let SuccessResult::Other(response) = call.result
        {
            call.result = SuccessResult::Chat(response);
        }
        self.inner.dispatch_success(call).await;
    }
}

impl StreamSeams for GatewayStreamSeams {
    type Response = Infallible;
    type Stream = Infallible;

    fn route_streaming_logging(
        &self,
        call: RouteStreamingLogging,
    ) -> Result<LoggingFuture, ReportedFailure> {
        let first_chunk = *self
            .first_chunk
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let router = Arc::clone(&self.runtime.streaming.router);
        let state = Arc::clone(&self.state);
        let redactor = Arc::clone(&self.redactor);
        let assembled = Arc::clone(&self.assembled);
        let work = async move {
            transfer(&state, &redactor, &call, first_chunk)?;
            let input = StreamLoggingInput {
                logging_obj: call.logging_obj,
                passthrough: call.success_handler,
                providers: Arc::new(observed(&router.providers, assembled)),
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
        };
        // Enqueue synchronously on drop so shutdown cannot close the worker before it sees the job.
        Ok(Box::pin(self.runtime.tasks.track_future(work)))
    }

    // The gateway reads its own upstream body, so the pass-through relay never runs here.
    fn chunk_processor(&self, call: ChunkProcessorCall<Infallible>) -> Infallible {
        match call.response {}
    }
}

fn observed(handlers: &ProviderChunkHandlers, assembled: Arc<AtomicBool>) -> ProviderChunkHandlers {
    ProviderChunkHandlers {
        anthropic: Arc::new(AssembledChunks {
            inner: Arc::clone(&handlers.anthropic),
            assembled,
        }),
        vertex: Arc::clone(&handlers.vertex),
        gemini: Arc::clone(&handlers.gemini),
        openai: Arc::clone(&handlers.openai),
    }
}

fn logging_object(
    runtime: &PassThroughRuntime,
    assembled: Arc<AtomicBool>,
) -> Arc<StreamLoggingObject> {
    Arc::new(StreamLoggingObject {
        slot: Mutex::new(None),
        dispatch: Arc::new(MessagesSuccessDispatch {
            inner: SuccessHandlerDispatch {
                callbacks: Arc::clone(&runtime.success),
            },
            assembled,
        }),
    })
}

fn transfer(
    state: &Mutex<LoggingState>,
    redactor: &Redactor,
    call: &RouteStreamingLogging,
    first_chunk: Option<DateTime<FixedOffset>>,
) -> Result<(), ReportedFailure> {
    let placeholder =
        logging_state(redactor, call.start_time).map_err(|error| ReportedFailure {
            kind: "GatewaySetupError".to_owned(),
            message: error.to_string(),
        })?;
    let mut logging = mem::replace(
        &mut *state.lock().unwrap_or_else(PoisonError::into_inner),
        placeholder,
    );
    if let Some(first) = first_chunk {
        update_completion_start_time(&mut logging, first);
    }
    let mut slot = call
        .logging_obj
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    *slot = Some(StreamLoggingState {
        logging,
        correlation: CorrelationContext::default(),
    });
    Ok(())
}

fn stream_port(
    server: &Shared,
    state: Arc<Mutex<LoggingState>>,
    redactor: Arc<Redactor>,
    body: IndexMap<String, Json>,
) -> Option<(
    Arc<GatewayStreamSeams>,
    MessagesStreamLogging<GatewayStreamSeams>,
)> {
    let Some(runtime) = server.pass_through_logging.get() else {
        tracing::warn!(
            "no pass-through logging runtime is built, so the messages stream is not logged"
        );
        return None;
    };
    let assembled = Arc::new(AtomicBool::new(false));
    let seams = Arc::new(GatewayStreamSeams {
        runtime: Arc::clone(runtime),
        state,
        redactor,
        first_chunk: Mutex::new(None),
        assembled: Arc::clone(&assembled),
    });
    let logging_obj = logging_object(runtime, assembled);
    let deps = StreamDeps {
        seams: Arc::clone(&seams),
        worker: Arc::clone(&runtime.messages_worker),
        slots: Arc::new(StreamSlots::default()),
        clock: Arc::clone(&runtime.clock),
        success_handler: Arc::clone(&runtime.passthrough),
    };
    Some((seams, MessagesStreamLogging::new(deps, logging_obj, body)))
}

// What HostSseStream keeps for one stream: the raw upstream chunks and the logging that bills them.
pub(super) struct StreamLog {
    pub(super) logging: MessagesStreamLogging<GatewayStreamSeams>,
    pub(super) chunks: Vec<Vec<u8>>,
    pub(super) superseded: Arc<AtomicBool>,
    seams: Arc<GatewayStreamSeams>,
    budget: Option<RetentionBudget>,
}

impl StreamLog {
    // Advisor subcalls run without the parent's logging state.
    pub(super) fn start(request: &NativeRequest) -> Option<Self> {
        let state = request.logging.as_ref()?;
        let server = request.shared.upgrade()?;
        let (seams, logging) = stream_port(
            &server,
            Arc::clone(state),
            Arc::new(request.host.anthropic.redactor.clone()),
            sent_body(state),
        )?;
        let limits = ApiLimits::default();
        Some(Self {
            logging,
            chunks: Vec::new(),
            superseded: Arc::clone(&request.superseded),
            seams,
            budget: Some(RetentionBudget {
                max_bytes: limits.max_json_bytes,
                max_chunks: limits.max_items,
                bytes: 0,
                chunks: 0,
            }),
        })
    }

    pub(super) fn collect(&mut self, bytes: &[u8]) {
        let Some(budget) = self.budget.as_mut() else {
            return;
        };
        if self.chunks.is_empty() {
            self.logging.record_first_chunk();
            *self
                .seams
                .first_chunk
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(self.seams.runtime.clock.now());
        }
        if let Err(error) = budget.accept(bytes.len()) {
            tracing::warn!(%error, chunks = budget.chunks, bytes = budget.bytes, "only the retained prefix of the messages stream will be logged");
            self.budget = None;
            return;
        }
        self.chunks.push(bytes.to_vec());
    }
}

// LiteLLM logs the body it sent, and an empty one when that is no JSON object
fn sent_body(state: &Mutex<LoggingState>) -> IndexMap<String, Json> {
    state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upstream_request
        .as_ref()
        .and_then(|sent| serde_json::from_slice(&sent.body).ok())
        .unwrap_or_default()
}
