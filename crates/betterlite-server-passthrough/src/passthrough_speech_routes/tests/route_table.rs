use std::future::pending;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_core::api::request_body::JsonObject;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use tokio::time::timeout;

use crate::passthrough_speech_routes::ports::SpeechSecretError;
use crate::passthrough_speech_routes::secret_failure;

use super::support::{AWS_ENV, AZURE_ENV, harness, json, request, send};

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn azure_routes_take_five_methods(#[case] method: &str) {
    let harness = harness(AZURE_ENV);
    let routed = send(
        &harness,
        request(method, "/azure_speech/speech/v1", "", master_caller()),
    )
    .await;
    let root = send(
        &harness,
        request(method, "/azure_speech/", "", master_caller()),
    )
    .await;
    assert_eq!(routed.status, StatusCode::CREATED);
    assert_eq!(root.status, StatusCode::BAD_REQUEST);
    assert!(
        root.detail
            .is_some_and(|detail| detail.starts_with("Unsupported Azure Speech path: /. "))
    );
}

#[rstest]
#[case::operation_get("GET", "/transcribe/ListTranscriptionJobs")]
#[case::operation_put("PUT", "/transcribe/ListTranscriptionJobs")]
#[case::sdk_get("GET", "/transcribe")]
#[case::sdk_delete("DELETE", "/transcribe")]
#[tokio::test]
async fn transcribe_routes_take_only_post(#[case] method: &str, #[case] uri: &str) {
    let harness = harness(AWS_ENV);
    let answer = send(&harness, request(method, uri, "{}", master_caller())).await;
    assert_eq!(answer.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(harness.signer.calls().is_empty());
}

#[rstest]
#[case::bare_azure("/azure_speech")]
#[case::v1_azure("/v1/azure_speech/speech/v1")]
#[case::v1_transcribe("/v1/transcribe/ListTranscriptionJobs")]
#[tokio::test]
async fn other_paths_are_not_routes(#[case] uri: &str) {
    let harness = harness(AZURE_ENV);
    let answer = send(&harness, request("POST", uri, "{}", master_caller())).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_request_without_auth_is_refused() {
    let harness = harness(AZURE_ENV);
    let mut unauthenticated = request("POST", "/azure_speech/speech/v1", "", master_caller());
    unauthenticated.extensions_mut().clear();
    let answer = send(&harness, unauthenticated).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.relay.calls().is_empty());
}

#[rstest]
#[case::endpoint("/azure_speech/speech/%ff")]
#[case::operation("/transcribe/%ff")]
#[tokio::test]
async fn invalid_utf8_is_refused_before_the_route_runs(#[case] uri: &str) {
    let harness = harness(AZURE_ENV);
    let answer = send(&harness, request("POST", uri, "", master_caller())).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.detail, None);
    assert!(harness.bodies.reads().is_empty());
    assert!(harness.relay.calls().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_secret_timeout_keeps_the_generic_error_response() {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let response = secret_failure(&SpeechSecretError::TimedOut(elapsed));
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<JsonObject>(&body).unwrap(),
        json(
            r#"{"error":{"message":"the speech pass-through settings could not be read","type":"internal_server_error"}}"#
        )
    );
}

#[tokio::test]
async fn a_principal_without_a_source_key_cannot_forward() {
    let harness = harness(AZURE_ENV);
    let mut caller = master_caller();
    caller.principal.source_key.0 = None;
    let call = request("POST", "/azure_speech/speech/v1", "", caller);
    let answer = send(&harness, call).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.relay.calls().is_empty());
}
