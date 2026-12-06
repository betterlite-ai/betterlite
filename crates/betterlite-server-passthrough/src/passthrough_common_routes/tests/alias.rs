use axum::body::to_bytes;
use axum::http::StatusCode;
use rstest::rstest;
use serde::Deserialize;

use super::support::{authenticated, body_json, send};
use super::testing::{ENVIRONMENT, RecordedCall, harness};
use crate::passthrough_openai_routes::helpers::MISSING_OPENAI_KEY;

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorMessage,
}

#[derive(Deserialize)]
struct ErrorMessage {
    message: String,
}

fn header<'call>(call: &'call RecordedCall, name: &str) -> Option<&'call str> {
    call.headers.get(name).map(String::as_str)
}

#[tokio::test]
async fn alias_relays_the_endpoint_to_openai() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated("POST", "/openai_passthrough/v1/responses"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the response body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
    assert_eq!(text, "relayed");
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].endpoint, "v1/responses");
    assert_eq!(calls[0].request_uri, "/openai_passthrough/v1/responses");
    assert_eq!(calls[0].target, "https://api.openai.com/v1/responses");
    assert_eq!(calls[0].provider.as_deref(), Some("openai"));
    assert_eq!(
        header(&calls[0], "authorization"),
        Some("Bearer openai-upstream")
    );
    assert_eq!(header(&calls[0], "api-key"), Some("openai-upstream"));
    assert!(!calls[0].streaming);
}

#[tokio::test]
async fn alias_drops_the_request_query_from_the_target() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated("POST", "/openai_passthrough/v1/models?limit=5"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = harness.parts.handler.calls();
    assert_eq!(calls[0].endpoint, "v1/models");
    assert_eq!(calls[0].target, "https://api.openai.com/v1/models");
}

#[tokio::test]
async fn alias_without_an_openai_key_is_500_with_the_message() {
    let harness = harness(&[]);
    let response = send(
        harness.router(),
        authenticated("POST", "/openai_passthrough/v1/responses"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: ErrorEnvelope = body_json(response).await;
    assert_eq!(body.error.message, MISSING_OPENAI_KEY);
    assert!(harness.parts.handler.calls().is_empty());
}

#[rstest]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn alias_answers_every_non_get_method(#[case] method: &str) {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated(method, "/openai_passthrough/v1/files/f-1"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.parts.handler.calls()[0].endpoint, "v1/files/f-1");
}
