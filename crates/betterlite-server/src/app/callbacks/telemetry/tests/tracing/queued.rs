use super::{CHAT, ENDPOINT, Enabled, MODEL, REPLY, Recording, launch, root};
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::inference::success_logging::tests::recording::record_successes;
use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::otel::plumbing::context::context_slots::AnchoredSpan;
use betterlite_logging::otel::proxy_runtime::slot::{
    anchor_request_root, enter_request_slot, enter_request_slot_sync, request_slot_scope,
};
use opentelemetry::context::FutureExt as _;
use opentelemetry::{
    Context, KeyValue,
    baggage::BaggageExt as _,
    global,
    trace::{Span as _, SpanId, SpanKind, TraceContextExt as _, Tracer as _},
};
use rstest::rstest;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, OnceCell};
use tokio_util::task::TaskTracker;

#[derive(Default)]
struct Queued {
    inherited: OnceCell<Option<String>>,
    finished: Notify,
}

#[async_trait]
impl CallbackLogger for Queued {
    fn callback_name(&self) -> &'static str {
        "identity_probe"
    }
    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        tokio::task::yield_now().await;
        let current = Context::current();
        let key = current.baggage().get("litellm.api_key.hash");
        self.inherited.set(key.map(ToString::to_string)).unwrap();
        global::tracer("test").start("queued callback").end();
        self.finished.notify_one();
        Ok(())
    }
}

#[rstest]
#[case::anchored(Enabled)]
#[case::excluded(Recording::ExcludeChat)]
#[tokio::test]
async fn queued_callback_identity(#[case] recording: Recording) {
    let provider = serve(
        reply("200 OK", &[("Content-Type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        MODEL,
        &provider.address.to_string(),
        "otel",
        "NO_CONTENT",
        recording,
    )
    .await;
    let probe = Arc::new(Queued::default());
    record_successes(&boot.state, &probe);
    let (slot, response) =
        request_slot_scope(boot.request("/v1/chat/completions", CHAT, true)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    provider.finish().unwrap();
    tokio::time::timeout(Duration::from_secs(5), probe.finished.notified())
        .await
        .unwrap();
    assert_eq!(
        probe.inherited.get().unwrap().as_deref(),
        Some("litellm_proxy_master_key")
    );
    let spans = boot.spans(ENDPOINT);
    let child = spans
        .iter()
        .find(|span| span.name == "queued callback")
        .unwrap();
    if matches!(recording, Recording::ExcludeChat) {
        assert!(!spans.iter().any(|span| span.span_kind == SpanKind::Server));
        assert_eq!(child.parent_span_id, SpanId::INVALID);
    } else {
        assert_eq!(child.parent_span_id, root(&spans).span_context.span_id());
    }
    let restored = boot
        .state
        .shared
        .http
        .tracker
        .spawn_blocking(move || enter_request_slot_sync(Some(slot), Context::current))
        .await
        .unwrap();
    assert_eq!(
        restored
            .baggage()
            .get("litellm.api_key.hash")
            .unwrap()
            .as_str(),
        "litellm_proxy_master_key"
    );
    assert!(
        Context::current()
            .baggage()
            .get("litellm.api_key.hash")
            .is_none()
    );
    assert!(
        child
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "litellm.api_key.hash"
                && entry.value.to_string() == "litellm_proxy_master_key")
    );
}

#[tokio::test]
async fn empty_slot_keeps_the_callers_context() {
    let outer = Context::current_with_value(42_u32);
    let (slot, ()) = request_slot_scope(async {
        assert_eq!(Context::current().get::<u32>(), Some(&42_u32));
    })
    .with_context(outer.clone())
    .await;
    enter_request_slot(Some(Arc::clone(&slot)), async {
        tokio::task::yield_now().await;
        assert_eq!(Context::current().get::<u32>(), Some(&42_u32));
        enter_request_slot_sync(Some(slot), || {
            assert_eq!(Context::current().get::<u32>(), Some(&42_u32));
        });
    })
    .with_context(outer)
    .await;
    assert!(Context::current().get::<u32>().is_none());
}

#[tokio::test]
async fn blocking_worker_restores_previous_context() {
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let parent = global::tracer("test").start("logging parent");
    let context = parent.span_context().clone();
    let root = AnchoredSpan {
        context: context.clone(),
        http_route: None,
    };
    let sealed =
        Context::current_with_span(parent).with_baggage([KeyValue::new("litellm.team.id", "ops")]);
    let (_, captured) = request_slot_scope(async {
        anchor_request_root(root, sealed.clone());
        logging_state().request_slot
    })
    .await;
    let tracker = TaskTracker::new();
    tracker
        .spawn_blocking(move || {
            let worker = Context::current_with_span(global::tracer("test").start("worker"));
            let _outer = worker.clone().attach();
            enter_request_slot_sync(captured, || {
                let current = Context::current();
                assert_eq!(current.span().span_context(), &context);
                assert_eq!(
                    current.baggage().get("litellm.team.id").unwrap().as_str(),
                    "ops"
                );
                global::tracer("test").start("blocking callback").end();
            });
            let restored = Context::current();
            assert_eq!(restored.span().span_context(), worker.span().span_context());
            assert!(restored.baggage().get("litellm.team.id").is_none());
        })
        .await
        .unwrap();
    sealed.span().end();
    let spans = boot.spans(ENDPOINT);
    let child = spans
        .iter()
        .find(|span| span.name == "blocking callback")
        .unwrap();
    assert_eq!(child.parent_span_id, sealed.span().span_context().span_id());
    assert!(child.attributes.iter().any(|entry| {
        entry.key.as_str() == "litellm.team.id" && entry.value.to_string() == "ops"
    }));
}
