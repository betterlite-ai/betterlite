use axum::body::Body;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use futures_util::future::BoxFuture;

use super::super::ports::SseOpener as _;
use super::super::sse::FirstByteSse;
use super::support;
use crate::first_byte_sse::ProducedResponse;
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::sse_error_frames::SseFailure;

#[tokio::test]
async fn the_real_opener_returns_the_produced_response() {
    let produced: BoxFuture<'static, Result<ProducedResponse, ProxyException>> =
        Box::pin(async { Ok(ProducedResponse::Plain(Response::new(Body::from("first")))) });
    let response = FirstByteSse.open(produced, None).await.unwrap();
    assert_eq!(support::body_text(response).await, "first");
}

#[test]
fn the_proxy_exception_fields_survive_the_sse_failure_conversion() {
    let failure = SseFailure::from(&support::proxy_error("502", "upstream_error", "down"));
    assert_eq!(failure.status_code, Some(502));
    assert_eq!(failure.code.as_deref(), Some("502"));
    assert_eq!(failure.error_type.as_deref(), Some("upstream_error"));
    assert_eq!(
        failure.detail,
        Some(Box::new(JsonValue::String("down".to_owned())))
    );
}
