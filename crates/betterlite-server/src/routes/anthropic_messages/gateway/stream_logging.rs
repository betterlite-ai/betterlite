use std::convert::Infallible;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::messages_stream_logging::seams::{
    ChunkProcessorCall, LoggingFuture, ReportedFailure, RouteStreamingLogging, StreamSeams,
};
use betterlite_core::api::messages_stream_logging::slots::StreamSlots;
use betterlite_core::api::messages_stream_logging::{MessagesStreamLogging, StreamDeps};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_state::events::update_completion_start_time;
use betterlite_logging::passthrough_stream_logging::build::StreamLoggingInput;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, SuccessHandlerDispatch,
};
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::host::{GatewayHost, logging_state};
use super::port::NativeRequest;
use crate::passthrough_runtime::PassThroughRuntime;

mod tests;

// One native stream's seams: the request's own state reaches the log only when the logging work runs.
pub(super) struct GatewayStreamSeams {
    runtime: Arc<PassThroughRuntime>,
    state: Arc<Mutex<LoggingState>>,
    host: Arc<GatewayHost>,
    // the core stamps its first-chunk time on the object's slot, which stays empty until the swap
    first_chunk: Mutex<Option<DateTime<FixedOffset>>>,
}

impl StreamSeams for GatewayStreamSeams {
    type Response = Infallible;
    type Stream = Infallible;

    fn route_streaming_logging(
        &self,
        call: RouteStreamingLogging,
    ) -> Result<LoggingFuture, ReportedFailure> {
        let placeholder =
            logging_state(&self.host.anthropic.redactor, call.start_time).map_err(|error| {
                ReportedFailure {
                    kind: "GatewaySetupError".to_owned(),
                    message: error.to_string(),
                }
            })?;
        let first_chunk = *self
            .first_chunk
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let input = StreamLoggingInput {
            logging_obj: call.logging_obj,
            passthrough: call.success_handler,
            providers: Arc::clone(&self.runtime.chunk_handlers),
            url_route: call.url_route.to_owned(),
            request_body: Some(Json::Object(call.request_body)),
            endpoint_type: call.endpoint_type,
            start_time: call.start_time,
            end_time: call.end_time,
            raw_bytes: call.raw_bytes,
            model: None,
        };
        let router = Arc::clone(&self.runtime.streaming.router);
        let state = Arc::clone(&self.state);
        Ok(Box::pin(async move {
            let mut logging = mem::replace(
                &mut *state.lock().unwrap_or_else(PoisonError::into_inner),
                placeholder,
            );
            if let Some(first) = first_chunk {
                update_completion_start_time(&mut logging, first);
            }
            *input
                .logging_obj
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(StreamLoggingState {
                logging,
                correlation: CorrelationContext::default(),
            });
            router.route_streaming_logging_to_handler(input).await;
            Ok(())
        }))
    }

    // The gateway reads its own upstream body, so the pass-through relay never runs here.
    fn chunk_processor(&self, call: ChunkProcessorCall<Infallible>) -> Infallible {
        match call.response {}
    }
}

// What HostSseStream keeps for one stream: the raw upstream chunks and the logging that bills them.
pub(super) struct StreamLog {
    pub(super) logging: MessagesStreamLogging<GatewayStreamSeams>,
    pub(super) chunks: Vec<Vec<u8>>,
    seams: Arc<GatewayStreamSeams>,
}

impl StreamLog {
    // A call without the request's state, like the router's, has nothing to log.
    pub(super) fn start(request: &NativeRequest) -> Option<Self> {
        let state = request.logging.as_ref()?;
        let server = request.shared.upgrade();
        let Some(runtime) = server
            .as_ref()
            .and_then(|live| live.pass_through_logging.get())
        else {
            tracing::warn!(
                "no pass-through logging runtime is built, so the messages stream is not logged"
            );
            return None;
        };
        let seams = Arc::new(GatewayStreamSeams {
            runtime: Arc::clone(runtime),
            state: Arc::clone(state),
            host: Arc::clone(&request.host),
            first_chunk: Mutex::new(None),
        });
        let logging_obj = Arc::new(StreamLoggingObject {
            slot: Mutex::new(None),
            dispatch: Arc::new(SuccessHandlerDispatch {
                callbacks: Arc::clone(&runtime.success),
            }),
        });
        let deps = StreamDeps {
            seams: Arc::clone(&seams),
            worker: Arc::clone(&runtime.messages_worker),
            slots: Arc::new(StreamSlots::default()),
            clock: Arc::clone(&runtime.clock),
            success_handler: Arc::clone(&runtime.passthrough),
        };
        Some(Self {
            logging: MessagesStreamLogging::new(deps, logging_obj, sent_body(state)),
            chunks: Vec::new(),
            seams,
        })
    }

    pub(super) fn collect(&mut self, bytes: &[u8]) {
        if self.chunks.is_empty() {
            self.logging.record_first_chunk();
            *self
                .seams
                .first_chunk
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(self.seams.runtime.clock.now());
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
