use std::collections::BTreeMap;
use std::future::{Future, poll_fn, ready};
use std::pin::{Pin, pin};
use std::str;
use std::sync::{Arc, Weak};
use std::task::{Context as TaskContext, Poll};

use crate::virtual_key_auth::request_route;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::response::Response;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_logging::otel::content_projections::{OutputResponse, RelayedChunk};
use betterlite_logging::otel::langfuse_root::LangfuseContentOtel;
use betterlite_logging::otel::logger_runtime::legacy::set_response_status_code;
use betterlite_logging::otel::v2_callback::phase::PhaseSpan;
use betterlite_openai::openai_base_config::Object as JsonMap;
use std::cell::Cell;
use tokio::sync::OnceCell;

use betterlite_logging::otel::model::metadata::wire::MetadataMap;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use http_body::{Body as HttpBody, Frame, SizeHint};
use opentelemetry::baggage::BaggageExt as _;
use opentelemetry::{Context, ContextGuard};

use opentelemetry::trace::{Span as _, Status, TraceContextExt as _};

use super::auth::RequestState;
use crate::state::ServerState;

// The fallback owner moves from the request future to its body so cancellation closes unfinished legacy roots.
struct Owner {
    state: Arc<RequestState>,
    pending: bool,
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(span) = self.state.legacy.get() {
            span.lock().end();
        } else if self.pending {
            self.state.server.span().end();
        }
    }
}

pub(crate) async fn mount<F, Serving>(request: Request, dispatch: F) -> Response
where
    F: FnOnce(Request) -> Serving,
    Serving: Future<Output = Response>,
{
    let server = request.extensions().get::<Arc<ServerState>>();
    if server.is_none_or(|state| state.virtual_key_auth.telemetry.is_none()) {
        return dispatch(request).await;
    }
    let (parts, body) = request.into_parts();
    let active = Arc::new(RequestState {
        route: request_route(&parts),
        server: Context::current(),
        legacy: OnceCell::new(),
        phase: OnceCell::new(),
        observation: OnceCell::new(),
        baggage: OnceCell::new(),
    });
    let mut owner = Owner {
        state: Arc::clone(&active),
        pending: true,
    };
    let context = Context::current().with_value(Arc::clone(&active));
    let mut serving = pin!(dispatch(Request::from_parts(parts, body)));
    let response = poll_fn(|cx| {
        let _base = active.downstream(context.clone()).attach();
        let _scope = PollScope(ATTACHED.take());
        if let Some(phase) = active.phase.get().and_then(Weak::upgrade) {
            ATTACHED.set(Some(phase.attach()));
        }
        serving.as_mut().poll(cx)
    })
    .await;
    owner.pending = false;
    observe(response, owner, active.downstream(context))
}

fn observe(response: Response, owner: Owner, live: Context) -> Response {
    if let Some(root) = owner.state.legacy.get() {
        set_response_status_code(Some(root), Some(i64::from(response.status().as_u16())));
    } else if response.status().is_client_error() {
        live.span()
            .set_status(Status::error(response.status().to_string()));
    }
    let streaming = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|kind| kind.starts_with("text/event-stream"));
    let capture = response.status().is_success() && owner.state.observation.get().is_some();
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

// OTel guards are thread-bound. Only the phase and baggage cross a yield. Nested polls restore the outer guard.
thread_local! {
    pub(super) static ATTACHED: Cell<Option<ContextGuard>> = const { Cell::new(None) };
}
struct PollScope(Option<ContextGuard>);
impl Drop for PollScope {
    fn drop(&mut self) {
        ATTACHED.set(self.0.take());
    }
}

pub(super) struct Phase(pub(super) Arc<PhaseSpan>);
impl Drop for Phase {
    fn drop(&mut self) {
        if Context::current().span().span_context() == &self.0.span.context {
            ATTACHED.set(None);
        }
    }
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
            && let Some(observation) = this.owner.state.observation.get()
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
