use std::convert::Infallible;
use std::mem;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_stream::RelayLimits;
use betterlite_core::api::messages_native_stream::http::HttpRelay;
use betterlite_core::api::messages_native_stream::registry::StreamRegistry;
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
use indexmap::IndexMap;

use super::host::logging_state;
use super::port::NativeRequest;
use super::port::stream::StreamServices;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::state::shared::Shared;
use failure::StreamFailureLog;

mod failure;
pub(crate) mod replay;
mod tests;

// One native stream's seams: the request's own state reaches the log only when the logging work runs.
pub(super) struct GatewayStreamSeams {
    pub(super) failure: failure::Pending,
    runtime: Arc<PassThroughRuntime>,
    state: Arc<Mutex<LoggingState>>,
    redactor: Arc<Redactor>,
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
        let router = Arc::clone(&self.runtime.streaming.router);
        let state = Arc::clone(&self.state);
        let redactor = Arc::clone(&self.redactor);
        let assembled = Arc::clone(&self.assembled);
        let work = async move {
            transfer(&state, &redactor, &call)?;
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

    // The native messages relay reads the upstream body directly.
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
) -> Result<(), ReportedFailure> {
    let placeholder =
        logging_state(redactor, call.start_time).map_err(|error| ReportedFailure {
            kind: "GatewaySetupError".to_owned(),
            message: error.to_string(),
        })?;
    let logging = mem::replace(
        &mut *state.lock().unwrap_or_else(PoisonError::into_inner),
        placeholder,
    );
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
        failure: failure::Pending::default(),
        runtime: Arc::clone(runtime),
        state,
        redactor,
        assembled: Arc::clone(&assembled),
    });
    let logging_obj = logging_object(runtime, assembled);
    let slots = Arc::new(StreamSlots::default());
    slots.arm_failure_hook(Arc::<GatewayStreamSeams>::clone(&seams));
    let deps = StreamDeps {
        seams: Arc::clone(&seams),
        worker: Arc::clone(&runtime.messages_worker),
        slots,
        clock: Arc::clone(&runtime.clock),
        success_handler: Arc::clone(&runtime.passthrough),
    };
    Some((seams, MessagesStreamLogging::new(deps, logging_obj, body)))
}

pub(super) struct StreamLog {
    logging: MessagesStreamLogging<GatewayStreamSeams>,
    pub(super) seams: Arc<GatewayStreamSeams>,
    services: Arc<StreamServices>,
    limits: RelayLimits,
    superseded: Arc<AtomicBool>,
    boundaries: ApiLimits,
    body: IndexMap<String, Json>,
}

impl StreamLog {
    // Advisor subcalls run without the parent's logging state.
    pub(super) fn start(request: &NativeRequest) -> Option<Self> {
        let state = request.logging.as_ref()?;
        let services = request.streams.as_ref()?;
        let server = request.shared.upgrade()?;
        let body = sent_body(state);
        let (seams, logging) = stream_port(
            &server,
            Arc::clone(state),
            Arc::new(request.host.anthropic.redactor.clone()),
            body.clone(),
        )?;
        Some(Self {
            logging,
            seams,
            services: Arc::clone(services),
            limits: services.limits.ok()?,
            superseded: Arc::clone(&request.superseded),
            boundaries: ApiLimits::default(),
            body,
        })
    }

    pub(super) fn relay(self) -> HttpRelay<GatewayStreamSeams, StreamFailureLog> {
        let failure = StreamFailureLog {
            seams: Arc::clone(&self.seams),
            exit: Arc::clone(&self.services.failure),
            superseded: Arc::clone(&self.superseded),
        };
        let count = self
            .seams
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .parked
            .detached_drains
            .clone();
        let registry = count.map_or_else(
            || Arc::clone(&self.services.registry),
            |shared| Arc::new(StreamRegistry::from(shared)),
        );
        HttpRelay {
            logging: self.logging,
            failure_logging: Arc::new(failure),
            request_body: self.body,
            limits: self.limits,
            registry,
            tasks: self.seams.runtime.tasks.clone(),
            boundaries: self.boundaries,
            superseded: self.superseded,
        }
    }
}

impl GatewayStreamSeams {
    pub(super) fn first_chunk(&self) {
        // A fallback shares the request state but replaces this stream and its still-empty log slot.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.completion_start_time.is_none() {
            update_completion_start_time(&mut state, self.runtime.clock.now());
        }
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
