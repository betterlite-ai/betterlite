use std::future::{Future, ready};
use std::mem::take;
use std::pin::Pin;
use std::str;
use std::sync::{Arc, PoisonError};
use std::task::{Context as TaskContext, Poll};

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{ParsedJson, parse_json_bytes};
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_logging::otel::content_projections::{OutputResponse, RelayedChunk};
use betterlite_logging::otel::langfuse_root::LangfuseContentOtel;
use betterlite_logging::otel::logger_runtime::legacy::set_response_status_code;
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_logging::otel::model::metadata::wire::MetadataMap;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use http_body::{Body as HttpBody, Frame, SizeHint};
use opentelemetry::Context;
use opentelemetry::baggage::BaggageExt as _;
use opentelemetry::context::FutureExt as _;
use opentelemetry::trace::{Span as _, Status, TraceContextExt as _};
use tokio::sync::OnceCell;

use super::auth::RequestState;
use crate::state::ServerState;

pub(super) struct TelemetryInputs<'request> {
    pub(super) server: &'request ServerState,
    pub(super) context: Context,
}

impl TelemetryInputs<'_> {
    pub(super) fn content(&self, path: &str) -> Option<Arc<LangfuseContentOtel>> {
        if !matches!(
            path,
            "/v1/messages" | "/v1/chat/completions" | "/chat/completions"
        ) || !self.context.span().is_recording()
        {
            return None;
        }
        let runtime = self.server.callback_loggers.runtime.as_ref().ok()?;
        let loggers = runtime
            .loggers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loggers.iter().find_map(|logger| {
            if let Some(CallbackHooks::LangfuseContent(wrapper)) = &logger.hooks {
                return Some(Arc::clone(wrapper));
            }
            None
        })
    }
}

// Inside B8680's span, around the ordinary auth and handler future. There is only one read of the request body.
pub(crate) async fn mount<F, Serving>(request: Request, dispatch: F) -> Response
where
    F: FnOnce(Request) -> Serving,
    Serving: Future<Output = Response>,
{
    let Some(state) = request.extensions().get::<Arc<ServerState>>() else {
        return dispatch(request).await;
    };
    if state.virtual_key_auth.telemetry.is_none() {
        return dispatch(request).await;
    }
    let inputs = TelemetryInputs {
        server: state,
        context: Context::current(),
    };
    let content = inputs.content(request.uri().path());
    let active = Arc::new(RequestState::default());
    let context = inputs.context.with_value(Arc::clone(&active));
    let Some(logger) = content else {
        let response = dispatch(request).with_context(context).await;
        finish(&active, &response);
        return response;
    };
    let messages = request.uri().path() == "/v1/messages";
    let data = Arc::new(OnceCell::new());
    let capture = Capture::Request(Arc::clone(&data));
    let observed = request.map(|body| Body::new(Observed::wrap(body, capture)));
    let response = dispatch(observed).with_context(context).await;
    finish(&active, &response);
    if !response.status().is_success() {
        return response;
    }
    with_output(response, logger, data, messages)
}

fn with_output(
    response: Response,
    logger: Arc<LangfuseContentOtel>,
    data: Arc<OnceCell<MetadataMap>>,
    messages: bool,
) -> Response {
    let streaming = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    let output = Capture::Response {
        logger,
        data,
        messages,
        streaming,
    };
    response.map(|body| Body::new(Observed::wrap(body, output)))
}

fn finish(state: &RequestState, response: &Response) {
    if let Some(root) = state.legacy.get() {
        set_response_status_code(Some(root), Some(i64::from(response.status().as_u16())));
        root.lock().end();
    } else if response.status().is_client_error() {
        Context::current()
            .span()
            .set_status(Status::error(response.status().to_string()));
    }
}

// B052 seals identity after the auth phase. Only the authenticated call inherits the resulting baggage.
pub(crate) async fn authenticated(request: Request, next: Next) -> Response {
    let current = Context::current();
    let Some(active) = current.get::<Arc<RequestState>>() else {
        return next.run(request).await;
    };
    let context = if let Some(bag) = active.baggage.get() {
        current.with_baggage(bag.clone())
    } else if let Some(root) = active.legacy.get() {
        current.with_remote_span_context(root.context.clone())
    } else {
        current
    };
    next.run(request).with_context(context).await
}

pub(super) enum Capture {
    Request(Arc<OnceCell<MetadataMap>>),
    Response {
        logger: Arc<LangfuseContentOtel>,
        data: Arc<OnceCell<MetadataMap>>,
        messages: bool,
        streaming: bool,
    },
}

impl Capture {
    fn complete(self, bytes: Vec<u8>) {
        match self {
            Self::Request(slot) => {
                if let ParsedJson::Object(object) = parse_json_bytes(&bytes)
                    && let Ok(data) = serde_json::to_value(object).and_then(serde_json::from_value)
                {
                    let _captured = slot.set(data);
                }
            }
            Self::Response {
                logger,
                data,
                messages,
                streaming,
            } => {
                let empty = MetadataMap::new();
                let input = data.get().unwrap_or(&empty);
                if streaming {
                    let chunks = relay(bytes, messages);
                    let stamped = logger.async_post_call_streaming_iterator_hook(
                        &empty,
                        stream::iter(chunks),
                        input,
                    );
                    let _finished = stamped.for_each(|_chunk| ready(())).now_or_never();
                } else if let Ok(value) = serde_json::from_slice::<OtelModelValue>(&bytes) {
                    let output = if messages {
                        OutputResponse::Other(&value)
                    } else {
                        OutputResponse::ModelResponse(&value)
                    };
                    logger.async_post_call_success_hook(input, &empty, &output);
                }
            }
        }
    }
}

fn relay(bytes: Vec<u8>, messages: bool) -> Vec<RelayedChunk> {
    if messages {
        return vec![RelayedChunk::Raw(bytes)];
    }
    let Ok(text) = str::from_utf8(&bytes) else {
        return Vec::new();
    };
    parsed_sse_events(text)
        .iter()
        .filter_map(|event| {
            let chunk = serde_json::to_value(event)
                .and_then(serde_json::from_value)
                .ok()?;
            Some(RelayedChunk::Chat(chunk))
        })
        .collect()
}

// The observation copy is bounded independently of the relay. The original frames, errors and trailers are untouched.
pub(super) struct Observed {
    body: Body,
    bytes: Vec<u8>,
    capture: Option<Capture>,
}

impl Observed {
    pub(super) fn wrap(body: Body, capture: Capture) -> Self {
        Self {
            body,
            bytes: Vec::new(),
            capture: Some(capture),
        }
    }
}

type RelayFrame = Poll<Option<Result<Frame<Bytes>, axum::Error>>>;

impl HttpBody for Observed {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> RelayFrame {
        let this = self.get_mut();
        let frame = Pin::new(&mut this.body).poll_frame(cx);
        if this.capture.is_some() {
            if let Poll::Ready(Some(Ok(part))) = &frame
                && let Some(data) = part.data_ref()
            {
                if this.bytes.len().saturating_add(data.len()) > ApiLimits::default().max_json_bytes
                {
                    this.capture = None;
                } else {
                    this.bytes.extend_from_slice(data);
                }
            }
            if matches!(frame, Poll::Ready(Some(Err(_)))) {
                this.capture = None;
            }
            if (matches!(frame, Poll::Ready(None)) || this.body.is_end_stream())
                && let Some(capture) = this.capture.take()
            {
                capture.complete(take(&mut this.bytes));
            }
        }
        frame
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
