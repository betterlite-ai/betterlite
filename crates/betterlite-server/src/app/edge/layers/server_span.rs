use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::otel_settings::FeatureFlag;
use betterlite_logging::otel::plumbing::context::context_slots::AnchoredSpan;
use betterlite_logging::otel::proxy_runtime::slot::{
    RequestSlot, anchor_request_root, enter_request_slot_sync, request_slot_scope,
};
use betterlite_logging::otel::server_span_policy::{ServerSpanPolicy, passthrough_span_name};
use http_body::{Body as HttpBody, Frame, SizeHint};
use opentelemetry::context::FutureExt as _;
use opentelemetry::trace::{Span as _, SpanKind, Status, TraceContextExt as _, Tracer as _};
use opentelemetry::{Context, KeyValue, global};
use opentelemetry_http::HeaderExtractor;

pub(crate) fn policy(env: &dyn EnvironmentLookup) -> Option<ServerSpanPolicy> {
    let enabled = FeatureFlag::default().enabled(env).unwrap_or_else(|error| {
        tracing::debug!(%error, "skipping OpenTelemetry server spans");
        false
    });
    ServerSpanPolicy::from_gate(enabled, env).unwrap_or_else(|error| {
        tracing::debug!(%error, "skipping OpenTelemetry server spans");
        None
    })
}

pub(crate) async fn trace(
    State(policy): State<Arc<ServerSpanPolicy>>,
    request: Request,
    next: Next,
) -> Response {
    if policy.is_excluded(request.uri().path()) {
        let (_, response) = request_slot_scope(next.run(request)).await;
        return response;
    }
    let (slot, (live, response)) = request_slot_scope(async move {
        let live = open(&request);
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

fn open(request: &Request) -> Context {
    let parent = global::get_text_map_propagator(|propagator| {
        propagator.extract(&HeaderExtractor(request.headers()))
    });
    let method = request.method().as_str();
    let path = request.uri().path();
    let tracer = global::tracer("betterlite-server");
    let mut span = tracer
        .span_builder(format!("{method} {path}"))
        .with_kind(SpanKind::Server)
        .with_attributes([
            KeyValue::new("http.request.method", method.to_owned()),
            KeyValue::new("url.path", path.to_owned()),
        ])
        .start_with_context(&tracer, &parent);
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
        let frame = enter_request_slot_sync(Some(Arc::clone(&this.slot)), || {
            Pin::new(&mut this.body).poll_frame(cx)
        });
        if matches!(frame, Poll::Ready(None | Some(Err(_)))) {
            this.live.span().end();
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

impl Drop for TracedBody {
    fn drop(&mut self) {
        self.live.span().end();
    }
}
