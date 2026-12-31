use super::{CHAT, ENDPOINT, REPLY, launch, root};
use crate::app::inference::success_logging::tests::recording::record_successes;
use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use opentelemetry::{
    global,
    trace::{Span as _, Tracer as _},
};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

#[derive(Default)]
struct Queued(Notify);

#[async_trait]
impl CallbackLogger for Queued {
    fn callback_name(&self) -> &'static str {
        "identity_probe"
    }
    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        tokio::task::yield_now().await;
        global::tracer("test").start("queued callback").end();
        self.0.notify_one();
        Ok(())
    }
}

#[tokio::test]
async fn queued_callback_identity() {
    let provider = serve(
        reply("200 OK", &[("Content-Type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        "openai/gpt-4o",
        &provider.address.to_string(),
        "otel",
        "NO_CONTENT",
        true,
    )
    .await;
    let probe = Arc::new(Queued::default());
    record_successes(&boot.state, &probe);
    let response = boot.request("/v1/chat/completions", CHAT, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    provider.finish().unwrap();
    tokio::time::timeout(Duration::from_secs(5), probe.0.notified())
        .await
        .unwrap();
    let spans = boot.spans(ENDPOINT);
    let child = spans
        .iter()
        .find(|span| span.name == "queued callback")
        .unwrap();
    let server = root(&spans);
    assert_eq!(child.parent_span_id, server.span_context.span_id());
    assert!(
        child
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "litellm.api_key.hash"
                && entry.value.to_string() == "litellm_proxy_master_key")
    );
}
