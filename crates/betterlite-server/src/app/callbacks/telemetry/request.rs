use super::auth::RequestState;
use crate::state::ServerState;
use crate::virtual_key_auth::request_route;
use axum::body::{Body, Bytes};
use axum::{extract::Request, http::HeaderMap, response::Response};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_guardrails::anthropic_sse::sse_stream::parsed_sse_events;
use betterlite_logging::otel::content_projections::{OutputResponse, RelayedChunk};
use betterlite_logging::otel::langfuse_root::LangfuseContentOtel;
use betterlite_logging::otel::logger_runtime::legacy::set_response_status_code;
use betterlite_logging::otel::model::metadata::wire::MetadataMap;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_logging::otel::proxy_runtime::slot::request_slot_scope;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use http_body::{Body as HttpBody, Frame, SizeHint};
use opentelemetry::trace::{Status, TraceContextExt as _};
use opentelemetry::{Context, ContextGuard};
use scopeguard::{ScopeGuard, guard};
use std::future::{Future, poll_fn, ready};
use std::pin::{Pin, pin};
use std::sync::{Arc, Weak};
use std::task::{Context as TaskContext, Poll};
use std::{cell::Cell, collections::BTreeMap, str};
use tokio::sync::OnceCell;

pub(crate) async fn mount<F, Serving>(request: Request, dispatch: F) -> Response
where
    F: FnOnce(Request) -> Serving,
    Serving: Future<Output = Response>,
{
    let server = request.extensions().get::<Arc<ServerState>>();
    let Some(server_state) = server.filter(|state| state.virtual_key_auth.telemetry.is_some())
    else {
        return dispatch(request).await;
    };
    let v2 = server_state.callback_loggers.otel_v2_enabled;
    // B8680 takes ownership of the SERVER span after dispatch returns headers.
    let pending = guard(v2.then(Context::current), |context| {
        if let Some(server) = context {
            server.span().end();
        }
    });
    let (parts, body) = request.into_parts();
    let active = Arc::new(RequestState {
        route: request_route(&parts),
        headers: controls(&parts.headers),
        legacy: OnceCell::new(),
        phase: OnceCell::new(),
        observation: OnceCell::new(),
        sealed: OnceCell::new(),
        rejection: OnceCell::new(),
    });
    // A logger can retain this parent for a call that never completes.
    let context = Context::current_with_value(Arc::downgrade(&active));
    let mut serving = pin!(dispatch(Request::from_parts(parts, body)));
    let (_, response) = request_slot_scope(poll_fn(|cx| {
        let _base = active.sealed.get().unwrap_or(&context).clone().attach();
        let _scope = guard(ATTACHED.take(), |previous| ATTACHED.set(previous));
        if let Some(phase) = active.phase.get().and_then(Weak::upgrade) {
            ATTACHED.set(Some(phase.attach()));
        }
        serving.as_mut().poll(cx)
    }))
    .await;
    drop(ScopeGuard::into_inner(pending));
    let live = active.sealed.get().cloned().unwrap_or(context);
    observe(response, &active, live)
}

fn controls(headers: &HeaderMap) -> BTreeMap<&'static str, String> {
    let keys = [
        "langfuse_trace_name",
        "langfuse_trace_user_id",
        "langfuse_session_id",
    ];
    keys.into_iter()
        .filter_map(|key| Some((key, headers.get(key)?.to_str().ok()?.to_owned())))
        .collect()
}

fn observe(response: Response, state: &RequestState, live: Context) -> Response {
    let status = response.status();
    let code = status.as_u16();
    match state.rejection.get() {
        Some(failure) => failure.record(&live, code),
        None if status.is_client_error() => {
            live.span().set_status(Status::error(status.to_string()))
        }
        None => (),
    }
    set_response_status_code(state.legacy.get(), Some(i64::from(code)));
    let kind = response.headers().get("content-type");
    let streaming = kind.is_some_and(|value| value.as_bytes().starts_with(b"text/event-stream"));
    let observation = state.observation.get().map(Arc::clone);
    let capture = status.is_success() && observation.is_some();
    response.map(|body| {
        Body::new(Observed {
            body,
            live,
            streaming,
            capture: capture.then(Vec::new),
            observation,
        })
    })
}

// OTel guards are thread-bound. Only the phase and baggage cross a yield. Nested polls restore the outer guard.
thread_local! {
    pub(super) static ATTACHED: Cell<Option<ContextGuard>> = const { Cell::new(None) };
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
            let frames = stream::iter(relay(bytes, self.messages));
            let stamped =
                self.logger
                    .async_post_call_streaming_iterator_hook(&empty, frames, &self.input);
            let _finished = stamped.for_each(|_chunk| ready(())).now_or_never();
        } else {
            let Ok(value) = serde_json::from_slice::<OtelModelValue>(&bytes) else {
                return;
            };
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
        .filter_map(|event| transcode(event).ok().map(RelayedChunk::Chat))
        .collect()
}

pub(super) fn capture_bytes(capture: &mut Option<Vec<u8>>, data: &[u8]) {
    let Some(bytes) = capture else { return };
    if bytes.len().saturating_add(data.len()) > ApiLimits::default().max_json_bytes {
        *capture = None;
    } else {
        bytes.extend_from_slice(data);
    }
}

// The observation copy is bounded independently of the relay.
struct Observed {
    body: Body,
    observation: Option<Arc<Observation>>,
    live: Context,
    streaming: bool,
    capture: Option<Vec<u8>>,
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
            capture_bytes(&mut this.capture, data);
        }
        if matches!(frame, Poll::Ready(Some(Err(_)))) {
            this.capture = None;
        }
        if (matches!(frame, Poll::Ready(None)) || this.body.is_end_stream())
            && let Some(bytes) = this.capture.take()
            && let Some(observation) = &this.observation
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
