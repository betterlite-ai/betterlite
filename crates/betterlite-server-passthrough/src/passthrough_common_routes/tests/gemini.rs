use std::sync::Arc;

use axum::http::StatusCode;
use indexmap::IndexMap;
use serde::Deserialize;

use super::support::{authenticated, body_json, send, with_header};
use super::testing::{ENVIRONMENT, FakeKeyAuth, FakeTargetUrl, default_parts, harness_with};
use crate::passthrough_common_routes::helpers::GEMINI_MISSING_KEY;

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorMessage,
}

#[derive(Deserialize)]
struct ErrorMessage {
    message: String,
}

#[tokio::test]
async fn gemini_replaces_the_caller_key_and_keeps_the_params() {
    let harness = harness_with(
        &[("GEMINI_API_KEY", "gemini-upstream")],
        default_parts(),
        Vec::new(),
    );
    let response = send(
        harness.gemini(),
        authenticated(
            "POST",
            "/gemini/v1beta/models/m:generateContent?key=caller&alt=sse&x=1&x=2",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.auth.seen(), vec!["Bearer caller"]);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].endpoint, "v1beta/models/m:generateContent");
    assert_eq!(calls[0].provider.as_deref(), Some("gemini"));
    let expected = IndexMap::from([
        ("key".to_owned(), "gemini-upstream".to_owned()),
        ("alt".to_owned(), "sse".to_owned()),
        ("x".to_owned(), "2".to_owned()),
    ]);
    assert_eq!(calls[0].query.as_ref(), Some(&expected));
}

#[tokio::test]
async fn gemini_query_key_wins_over_the_header() {
    let harness = harness_with(&ENVIRONMENT, default_parts(), Vec::new());
    let request = with_header(
        authenticated(
            "POST",
            "/gemini/v1beta/models/m:generateContent?key=query-key",
        ),
        "x-goog-api-key",
        "header-key",
    );
    let response = send(harness.gemini(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.auth.seen(), vec!["Bearer query-key"]);
}

#[tokio::test]
async fn gemini_empty_query_key_falls_through_to_the_header() {
    let harness = harness_with(&ENVIRONMENT, default_parts(), Vec::new());
    let request = with_header(
        authenticated("POST", "/gemini/v1beta/models/m:generateContent?key="),
        "x-goog-api-key",
        "header-key",
    );
    let response = send(harness.gemini(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.auth.seen(), vec!["Bearer header-key"]);
}

#[tokio::test]
async fn gemini_header_key_alone_authenticates() {
    let harness = harness_with(&ENVIRONMENT, default_parts(), Vec::new());
    let request = with_header(
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
        "x-goog-api-key",
        "header-key",
    );
    let response = send(harness.gemini(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.auth.seen(), vec!["Bearer header-key"]);
}

#[tokio::test]
async fn gemini_without_a_key_sends_the_text_bearer_none() {
    let harness = harness_with(&ENVIRONMENT, default_parts(), Vec::new());
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.auth.seen(), vec!["Bearer None"]);
}

#[tokio::test]
async fn gemini_auth_failure_returns_the_auth_response() {
    let mut parts = default_parts();
    parts.auth = Arc::new(FakeKeyAuth::rejecting(StatusCode::UNAUTHORIZED));
    let harness = harness_with(&ENVIRONMENT, parts, Vec::new());
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(harness.parts.targets.seen().is_empty());
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn gemini_missing_upstream_key_is_500_with_the_message() {
    let harness = harness_with(&[], default_parts(), Vec::new());
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: ErrorEnvelope = body_json(response).await;
    assert_eq!(body.error.message, GEMINI_MISSING_KEY);
    assert_eq!(harness.parts.auth.seen(), vec!["Bearer None"]);
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn gemini_reads_the_configured_base() {
    let harness = harness_with(
        &[
            ("GEMINI_API_KEY", "gemini-upstream"),
            ("GEMINI_API_BASE", "http://localhost:9000/proxy"),
        ],
        default_parts(),
        Vec::new(),
    );
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(
        calls[0].target,
        "http://localhost:9000/proxy/v1beta/models/m:generateContent"
    );
}

#[tokio::test]
async fn gemini_empty_base_uses_the_default() {
    let harness = harness_with(
        &[
            ("GEMINI_API_KEY", "gemini-upstream"),
            ("GEMINI_API_BASE", ""),
        ],
        default_parts(),
        Vec::new(),
    );
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.targets.seen()[0].0,
        "https://generativelanguage.googleapis.com"
    );
}

#[tokio::test]
async fn gemini_target_failure_is_500() {
    let mut parts = default_parts();
    parts.targets = Arc::new(FakeTargetUrl::failing());
    let harness = harness_with(&[("GEMINI_API_KEY", "gemini-upstream")], parts, Vec::new());
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: ErrorEnvelope = body_json(response).await;
    assert_eq!(
        body.error.message,
        "the provider api base https://generativelanguage.googleapis.com is not a valid URL"
    );
    assert!(harness.parts.handler.calls().is_empty());
}
