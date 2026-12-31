use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;
use std::str;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_logging::otel::content_projections::{OutputResponse, RelayedChunk};
use betterlite_logging::otel::langfuse_root::LangfuseContentOtel;
use betterlite_logging::otel::logger_runtime::legacy::set_response_status_code;
use betterlite_openai::openai_base_config::Object as JsonMap;

use betterlite_logging::otel::model::metadata::wire::MetadataMap;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use http_body::{Body as HttpBody, Frame, SizeHint};
use opentelemetry::Context;
use opentelemetry::baggage::BaggageExt as _;
use opentelemetry::context::FutureExt as _;
use opentelemetry::trace::{Span as _, Status, TraceContextExt as _};

use super::auth::RequestState;
use crate::state::ServerState;

// The owner starts on the request future and moves into the body after headers.
// A completion callback can close the legacy span first. Cancellation still has a final owner.
struct Owner(Arc<RequestState>);
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(span) = self.0.legacy.get() {
            span.lock().end();
        }
    }
}

pub(crate) async fn mount<F, Serving>(request: Request, dispatch: F) -> Response
where
    F: FnOnce(Request) -> Serving,
    Serving: Future<Output = Response>,
{
    let Some(server) = request.extensions().get::<Arc<ServerState>>() else {
        return dispatch(request).await;
    };
    if server.virtual_key_auth.telemetry.is_none() {
        return dispatch(request).await;
    }
    let active = Arc::new(RequestState::default());
    let owner = Owner(Arc::clone(&active));
    let context = Context::current().with_value(Arc::clone(&active));
    let response = dispatch(request).with_context(context.clone()).await;
    if let Some(root) = active.legacy.get() {
        set_response_status_code(Some(root), Some(i64::from(response.status().as_u16())));
    } else if response.status().is_client_error() {
        context
            .span()
            .set_status(Status::error(response.status().to_string()));
    }
    let streaming = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    let capture = response.status().is_success() && active.observation.get().is_some();
    let live = active.downstream(context);
    response.map(|body| {
        Body::new(Observed {
            body,
            owner,
            live,
            streaming,
            capture: Capture(capture.then(Vec::new)),
        })
    })
}

impl RequestState {
    fn downstream(&self, current: Context) -> Context {
        if let Some(bag) = self.baggage.get() {
            current.with_baggage(bag.clone())
        } else if let Some(root) = self.legacy.get() {
            current.with_remote_span_context(root.context.clone())
        } else {
            current
        }
    }
}

pub(crate) async fn authenticated(request: Request, next: Next) -> Response {
    let current = Context::current();
    let Some(active) = current.get::<Arc<RequestState>>() else {
        return next.run(request).await;
    };
    next.run(request)
        .with_context(active.downstream(current.clone()))
        .await
}

pub(super) struct Observation {
    logger: Arc<LangfuseContentOtel>,
    input: MetadataMap,
    messages: bool,
}

impl Observation {
    pub(super) fn new(data: &JsonMap, logger: Arc<LangfuseContentOtel>, messages: bool) -> Self {
        let fields: BTreeMap<_, _> = ["system", "messages", "input"]
            .into_iter()
            .filter_map(|field| data.get(field).map(|value| (field, value)))
            .collect();
        let input = serde_json::to_vec(&fields)
            .ok()
            .filter(|bytes| bytes.len() <= ApiLimits::default().max_json_bytes)
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            logger,
            input,
            messages,
        }
    }

    fn complete(&self, bytes: Vec<u8>, streaming: bool) {
        let empty = MetadataMap::new();
        if streaming {
            let chunks = relay(bytes, self.messages);
            let stamped = self.logger.async_post_call_streaming_iterator_hook(
                &empty,
                stream::iter(chunks),
                &self.input,
            );
            let _finished = stamped.for_each(|_chunk| ready(())).now_or_never();
        } else if let Ok(value) = serde_json::from_slice::<OtelModelValue>(&bytes) {
            let output = if self.messages {
                OutputResponse::Other(&value)
            } else {
                OutputResponse::ModelResponse(&value)
            };
            self.logger
                .async_post_call_success_hook(&self.input, &empty, &output);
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

pub(super) struct Capture(pub(super) Option<Vec<u8>>);
impl Capture {
    pub(super) fn append(&mut self, data: &[u8]) {
        if let Some(bytes) = &mut self.0 {
            if bytes.len().saturating_add(data.len()) > ApiLimits::default().max_json_bytes {
                self.0 = None;
            } else {
                bytes.extend_from_slice(data);
            }
        }
    }
}

// The observation copy is bounded independently of the relay.
struct Observed {
    body: Body,
    owner: Owner,
    live: Context,
    streaming: bool,
    capture: Capture,
}

type RelayFrame = Poll<Option<Result<Frame<Bytes>, axum::Error>>>;
impl HttpBody for Observed {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> RelayFrame {
        let this = self.get_mut();
        let _attached = this.live.clone().attach();
        let frame = Pin::new(&mut this.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(part))) = &frame
            && let Some(data) = part.data_ref()
        {
            this.capture.append(data);
        }
        if matches!(frame, Poll::Ready(Some(Err(_)))) {
            this.capture.0 = None;
        }
        if (matches!(frame, Poll::Ready(None)) || this.body.is_end_stream())
            && let Some(bytes) = this.capture.0.take()
            && let Some(observation) = this.owner.0.observation.get()
        {
            observation.complete(bytes, this.streaming);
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
