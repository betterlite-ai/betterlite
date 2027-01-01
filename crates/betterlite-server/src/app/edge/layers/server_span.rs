use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_logging::otel::plumbing::context::context_slots::AnchoredSpan;
use betterlite_logging::otel::proxy_runtime::slot::{
    RequestSlot, anchor_request_root, enter_request_slot_sync, request_slot_scope,
};
use betterlite_logging::otel::server_span_policy::{ServerSpanPolicy, passthrough_span_name};
use http_body::{Body as HttpBody, Frame, SizeHint};
use opentelemetry::context::FutureExt as _;
use opentelemetry::global::BoxedTracer;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::noop::NoopTracer;
use opentelemetry::trace::{
    Span as _, SpanKind, Status, TraceContextExt as _, Tracer as _, TracerProvider as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;

use crate::app::callbacks::telemetry::otel_v2_enabled;

pub(crate) struct ServerSpans {
    policy: ServerSpanPolicy,
    tracer: BoxedTracer,
    propagator: TraceContextPropagator,
}

pub(crate) fn policy(
    env: &BTreeMap<String, String>,
    provider: Option<&SdkTracerProvider>,
) -> Option<ServerSpans> {
    let enabled = otel_v2_enabled(env);
    let policy = ServerSpanPolicy::from_gate(enabled, env).unwrap_or_else(|error| {
        tracing::debug!(%error, "skipping OpenTelemetry server spans");
        None
    })?;
    let tracer = match provider {
        Some(active) => BoxedTracer::new(Box::new(active.tracer("betterlite-server"))),
        None => BoxedTracer::new(Box::new(NoopTracer::new())),
    };
    Some(ServerSpans {
        policy,
        tracer,
        propagator: TraceContextPropagator::new(),
    })
}

pub(crate) async fn trace(
    State(spans): State<Arc<ServerSpans>>,
    request: Request,
    next: Next,
) -> Response {
    if spans.policy.is_excluded(request.uri().path()) {
        let (_, response) = request_slot_scope(next.run(request)).await;
        return response;
    }
    let (slot, (live, response)) = request_slot_scope(async move {
        let live = open(&request, &spans);
        let response = next.run(request).with_context(live.clone()).await;
        (live, response)
    })
    .await;
    let status = response.status();
    live.span().set_attribute(KeyValue::new(
        "http.response.status_code",
        i64::from(status.as_u16()),
    ));
    if status.is_server_error() {
        live.span().set_status(Status::error(status.to_string()));
    }
    response.map(|body| Body::new(TracedBody { body, slot, live }))
}

fn open(request: &Request, spans: &ServerSpans) -> Context {
    let parent = spans
        .propagator
        .extract(&HeaderExtractor(request.headers()));
    let method = request.method().as_str();
    let path = request.uri().path();
    let mut span = spans
        .tracer
        .span_builder(format!("{method} {path}"))
        .with_kind(SpanKind::Server)
        .with_attributes([
            KeyValue::new("http.request.method", method.to_owned()),
            KeyValue::new("url.path", path.to_owned()),
        ])
        .start_with_context(&spans.tracer, &parent);
    let route = if span.is_recording()
        && let Some(passthrough) = passthrough_span_name(method, path)
    {
        span.update_name(passthrough.name);
        passthrough.route
    } else {
        path.to_owned()
    };
    span.set_attribute(KeyValue::new("http.route", route.clone()));
    let anchor = AnchoredSpan {
        context: span.span_context().clone(),
        http_route: Some(route),
    };
    let live = parent.with_span(span);
    anchor_request_root(anchor, live.clone());
    live
}

struct TracedBody {
    body: Body,
    slot: Arc<RequestSlot>,
    live: Context,
}

impl HttpBody for TracedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let _attached = this.live.clone().attach();
        enter_request_slot_sync(Some(Arc::clone(&this.slot)), || {
            let frame = Pin::new(&mut this.body).poll_frame(cx);
            if matches!(frame, Poll::Ready(None | Some(Err(_)))) {
                this.live.span().end();
            }
            frame
        })
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

impl Drop for TracedBody {
    fn drop(&mut self) {
        let _attached = self.live.clone().attach();
        enter_request_slot_sync(Some(Arc::clone(&self.slot)), || self.live.span().end());
    }
}
