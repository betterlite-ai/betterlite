use std::sync::Arc;

use axum::body::to_bytes;
use axum::http::StatusCode;
use rstest::rstest;

use super::support::{authenticated, request, send};
use super::testing::{
    ENVIRONMENT, FakeStreaming, RecordedCall, default_parts, harness, harness_with,
};
use crate::passthrough_common_routes::helpers::INVALID_CREDENTIAL_HEADER;

fn authorization(call: &RecordedCall) -> Option<&str> {
    call.headers.get("authorization").map(String::as_str)
}

fn content_type(call: &RecordedCall) -> Option<&str> {
    call.headers.get("content-type").map(String::as_str)
}

#[tokio::test]
async fn cohere_sends_the_bearer_header_to_the_default_base() {
    let harness = harness(&[("COHERE_API_KEY", "cohere-upstream")]);
    let response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].target, "https://api.cohere.com/v1/chat");
    assert!(calls[0].provider.is_none());
    assert_eq!(authorization(&calls[0]), Some("Bearer cohere-upstream"));
    assert!(!calls[0].streaming);
}

#[tokio::test]
async fn cohere_reads_the_configured_base() {
    let harness = harness(&[
        ("COHERE_API_KEY", "cohere-upstream"),
        ("COHERE_API_BASE", "https://cohere.example/v2"),
    ]);
    let response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].target, "https://cohere.example/v2/v1/chat");
}

#[tokio::test]
async fn cohere_empty_base_uses_the_default() {
    let harness = harness(&[
        ("COHERE_API_KEY", "cohere-upstream"),
        ("COHERE_API_BASE", ""),
    ]);
    let response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.targets.seen()[0].0, "https://api.cohere.com");
}

#[tokio::test]
async fn cohere_without_a_key_sends_the_text_bearer_none() {
    let harness = harness(&[]);
    let response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        authorization(&harness.parts.handler.calls()[0]),
        Some("Bearer None")
    );
}

#[tokio::test]
async fn mistral_takes_the_streaming_flag_from_the_request() {
    let mut parts = default_parts();
    parts.streaming = Arc::new(FakeStreaming::new(true));
    let harness = harness_with(
        &[("MISTRAL_API_KEY", "mistral-upstream")],
        parts,
        Vec::new(),
    );
    let response = send(
        harness.router(),
        authenticated("POST", "/mistral/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert!(calls[0].streaming);
    assert_eq!(
        calls[0].target,
        "https://api.mistral.ai/v1/chat/completions"
    );
    assert_eq!(authorization(&calls[0]), Some("Bearer mistral-upstream"));
    assert!(calls[0].provider.is_none());
}

#[tokio::test]
async fn mistral_body_read_failure_returns_the_port_response() {
    let mut parts = default_parts();
    parts.streaming = Arc::new(FakeStreaming::failing());
    let harness = harness_with(
        &[("MISTRAL_API_KEY", "mistral-upstream")],
        parts,
        Vec::new(),
    );
    let response = send(
        harness.router(),
        authenticated("POST", "/mistral/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(harness.parts.handler.calls().is_empty());
}

#[tokio::test]
async fn mistral_without_a_key_sends_the_text_bearer_none() {
    let harness = harness(&[]);
    let response = send(
        harness.router(),
        authenticated("POST", "/mistral/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        authorization(&harness.parts.handler.calls()[0]),
        Some("Bearer None")
    );
}

#[tokio::test]
async fn typesafe_sends_the_json_content_type_and_the_provider() {
    let harness = harness(&[("TYPESAFE_API_KEY", "typesafe-upstream")]);
    let response = send(harness.router(), authenticated("POST", "/typesafe/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].target, "https://api.typesafe.ai/v1/chat");
    assert_eq!(calls[0].provider.as_deref(), Some("typesafe"));
    assert_eq!(authorization(&calls[0]), Some("Bearer typesafe-upstream"));
    assert_eq!(content_type(&calls[0]), Some("application/json"));
    assert!(!calls[0].streaming);
}

#[tokio::test]
async fn typesafe_reads_the_configured_base() {
    let harness = harness(&[
        ("TYPESAFE_API_KEY", "typesafe-upstream"),
        ("TYPESAFE_API_BASE", "https://typesafe.example"),
    ]);
    let response = send(harness.router(), authenticated("POST", "/typesafe/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        harness.parts.handler.calls()[0].target,
        "https://typesafe.example/v1/chat"
    );
}

#[tokio::test]
async fn typesafe_without_a_key_sends_the_text_bearer_none() {
    let harness = harness(&[]);
    let response = send(harness.router(), authenticated("POST", "/typesafe/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        authorization(&harness.parts.handler.calls()[0]),
        Some("Bearer None")
    );
}

#[tokio::test]
async fn openrouter_builds_through_the_stripped_default_root() {
    let harness = harness(&[("OPENROUTER_API_KEY", "openrouter-upstream")]);
    let response = send(
        harness.router(),
        authenticated("POST", "/openrouter/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(
        calls[0].target,
        "https://openrouter.ai/api/v1/chat/completions"
    );
    assert_eq!(calls[0].provider.as_deref(), Some("openrouter"));
    assert_eq!(authorization(&calls[0]), Some("Bearer openrouter-upstream"));
    assert_eq!(content_type(&calls[0]), Some("application/json"));
    assert!(!calls[0].streaming);
}

#[tokio::test]
async fn openrouter_strips_the_v1_from_the_configured_base() {
    let harness = harness(&[
        ("OPENROUTER_API_KEY", "openrouter-upstream"),
        ("OPENROUTER_API_BASE", "https://openrouter.example/v1"),
    ]);
    let response = send(
        harness.router(),
        authenticated("POST", "/openrouter/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(
        calls[0].target,
        "https://openrouter.example/v1/chat/completions"
    );
}

#[tokio::test]
async fn openrouter_without_a_key_sends_the_text_bearer_none() {
    let harness = harness(&[]);
    let response = send(
        harness.router(),
        authenticated("POST", "/openrouter/v1/chat/completions"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        authorization(&harness.parts.handler.calls()[0]),
        Some("Bearer None")
    );
}

#[tokio::test]
async fn an_invalid_credential_header_is_500() {
    let harness = harness(&[("COHERE_API_KEY", "bad\nkey")]);
    let response = send(harness.router(), authenticated("POST", "/cohere/v1/chat")).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the response body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the body is UTF-8");
    assert!(text.contains(INVALID_CREDENTIAL_HEADER), "{text}");
    assert!(harness.parts.handler.calls().is_empty());
}

#[rstest]
#[case::cohere("/cohere/v1/chat")]
#[case::mistral("/mistral/v1/chat/completions")]
#[case::typesafe("/typesafe/v1/chat")]
#[case::openrouter("/openrouter/v1/chat/completions")]
#[case::anthropic("/anthropic/v1/messages")]
#[case::cursor("/cursor/v0/agents")]
#[case::openai_passthrough("/openai_passthrough/v1/files")]
#[tokio::test]
async fn every_authenticated_route_without_a_key_is_500(#[case] uri: &str) {
    let harness = harness(&ENVIRONMENT);
    let response = send(harness.router(), request("POST", uri)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.parts.handler.calls().is_empty());
}
