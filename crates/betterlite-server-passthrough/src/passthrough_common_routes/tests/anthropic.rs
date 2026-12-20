use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_auth::passthrough::caller_headers::error::ANTHROPIC_MISSING_CREDENTIAL;
use serde::Deserialize;

use super::support::{authenticated, body_json, send, with_header};
use super::testing::{
    ENVIRONMENT, FakeStreaming, RecordedCall, credentials_with_deployment, default_parts, harness,
    harness_with, harness_with_credentials,
};

#[derive(Deserialize)]
struct DetailEnvelope {
    detail: String,
}

fn header<'call>(call: &'call RecordedCall, name: &str) -> Option<&'call str> {
    call.headers.get(name).map(String::as_str)
}

#[tokio::test]
async fn anthropic_proxy_key_becomes_the_x_api_key_header() {
    let harness = harness(&[("ANTHROPIC_API_KEY", "anthropic-upstream")]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].target, "https://api.anthropic.com/v1/messages");
    assert!(calls[0].provider.is_none());
    assert_eq!(header(&calls[0], "x-api-key"), Some("anthropic-upstream"));
    assert_eq!(header(&calls[0], "authorization"), None);
    assert!(!calls[0].streaming);
}

#[tokio::test]
async fn anthropic_oauth_key_becomes_a_bearer_authorization() {
    let harness = harness(&[("ANTHROPIC_API_KEY", "sk-ant-oat01-token")]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(
        header(&calls[0], "authorization"),
        Some("Bearer sk-ant-oat01-token")
    );
    assert_eq!(header(&calls[0], "x-api-key"), None);
}

#[tokio::test]
async fn anthropic_auth_token_falls_back_to_a_bearer_authorization() {
    let harness = harness(&[("ANTHROPIC_AUTH_TOKEN", "token")]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(header(&calls[0], "authorization"), Some("Bearer token"));
    assert_eq!(header(&calls[0], "x-api-key"), None);
}

#[tokio::test]
async fn anthropic_empty_api_key_still_wins_over_the_auth_token() {
    let harness = harness(&[("ANTHROPIC_API_KEY", ""), ("ANTHROPIC_AUTH_TOKEN", "token")]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(header(&calls[0], "x-api-key"), Some(""));
    assert_eq!(header(&calls[0], "authorization"), None);
}

#[tokio::test]
async fn anthropic_caller_x_api_key_survives_without_a_proxy_key() {
    let harness = harness(&[]);
    let request = with_header(
        authenticated("POST", "/anthropic/v1/messages"),
        "x-api-key",
        "caller-key",
    );
    let response = send(harness.router(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(header(&calls[0], "x-api-key"), Some("caller-key"));
}

#[tokio::test]
async fn anthropic_caller_authorization_survives_without_a_proxy_key() {
    let harness = harness(&[]);
    let request = with_header(
        authenticated("POST", "/anthropic/v1/messages"),
        "authorization",
        "Bearer caller-token",
    );
    let response = send(harness.router(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(
        header(&calls[0], "authorization"),
        Some("Bearer caller-token")
    );
}

#[tokio::test]
async fn anthropic_without_any_credential_is_401_with_the_detail() {
    let harness = harness(&[]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: DetailEnvelope = body_json(response).await;
    assert_eq!(body.detail, ANTHROPIC_MISSING_CREDENTIAL);
    assert_eq!(
        harness.parts.targets.seen()[0].0,
        "https://api.anthropic.com"
    );
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn anthropic_proxy_header_wins_over_the_caller_header() {
    let harness = harness(&[("ANTHROPIC_API_KEY", "anthropic-upstream")]);
    let request = with_header(
        authenticated("POST", "/anthropic/v1/messages"),
        "x-api-key",
        "caller-key",
    );
    let response = send(harness.router(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(header(&calls[0], "x-api-key"), Some("anthropic-upstream"));
}

#[tokio::test]
async fn anthropic_proxy_key_keeps_the_caller_authorization() {
    let harness = harness(&[("ANTHROPIC_API_KEY", "anthropic-upstream")]);
    let request = with_header(
        authenticated("POST", "/anthropic/v1/messages"),
        "authorization",
        "Bearer caller-token",
    );
    let response = send(harness.router(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(
        header(&calls[0], "authorization"),
        Some("Bearer caller-token")
    );
    assert_eq!(header(&calls[0], "x-api-key"), Some("anthropic-upstream"));
}

#[tokio::test]
async fn anthropic_configured_key_header_drops_the_caller_header() {
    let mut parts = default_parts();
    parts.caller_headers.litellm_key_header_name = Some("x-custom-key".to_owned());
    let harness = harness_with(
        &[("ANTHROPIC_API_KEY", "anthropic-upstream")],
        parts,
        Vec::new(),
    );
    let request = with_header(
        authenticated("POST", "/anthropic/v1/messages"),
        "x-custom-key",
        "operator-secret",
    );
    let response = send(harness.router(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(header(&calls[0], "x-custom-key"), None);
    assert_eq!(header(&calls[0], "x-api-key"), Some("anthropic-upstream"));
}

#[tokio::test]
async fn anthropic_reads_the_anthropic_api_base_first() {
    let harness = harness(&[
        ("ANTHROPIC_API_KEY", "anthropic-upstream"),
        ("ANTHROPIC_API_BASE", "https://anthropic.example"),
    ]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://anthropic.example/v1/messages"
    );
}

#[tokio::test]
async fn anthropic_empty_api_base_falls_to_the_base_url() {
    let harness = harness(&[
        ("ANTHROPIC_API_KEY", "anthropic-upstream"),
        ("ANTHROPIC_API_BASE", ""),
        ("ANTHROPIC_BASE_URL", "https://base.example"),
    ]);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://base.example/v1/messages"
    );
}

#[tokio::test]
async fn anthropic_streaming_flag_comes_from_the_port() {
    let mut parts = default_parts();
    parts.streaming = Arc::new(FakeStreaming::new(true));
    let harness = harness_with(
        &[("ANTHROPIC_API_KEY", "anthropic-upstream")],
        parts,
        Vec::new(),
    );
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(harness.parts.handler.calls()[0].streaming);
}

#[tokio::test]
async fn anthropic_body_read_failure_returns_the_port_response() {
    let mut parts = default_parts();
    parts.streaming = Arc::new(FakeStreaming::failing());
    let harness = harness_with(
        &[("ANTHROPIC_API_KEY", "anthropic-upstream")],
        parts,
        Vec::new(),
    );
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn anthropic_empty_deployment_key_counts_as_none() {
    let router = credentials_with_deployment(&[], "anthropic", Some(""));
    let harness = harness_with_credentials(router, default_parts(), Vec::new());
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: DetailEnvelope = body_json(response).await;
    assert_eq!(body.detail, ANTHROPIC_MISSING_CREDENTIAL);
}

#[tokio::test]
async fn anthropic_uses_the_default_base_with_the_shared_environment() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated("POST", "/anthropic/v1/messages"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.targets.seen()[0].0,
        "https://api.anthropic.com"
    );
    assert_eq!(
        header(&harness.parts.handler.calls()[0], "x-api-key"),
        Some("anthropic-upstream")
    );
}
