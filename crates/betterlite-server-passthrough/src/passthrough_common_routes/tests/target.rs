use axum::http::StatusCode;
use rstest::rstest;

use super::support::{authenticated, send, with_body};
use super::testing::{ENVIRONMENT, harness};
use crate::passthrough_common_routes::helpers::{is_url_streaming, openrouter_api_root};

#[rstest]
#[case::path_segment(
    "https://generativelanguage.googleapis.com/v1beta/models/gemini:streamGenerateContent",
    true
)]
#[case::base_query("https://proxy.example/v1/chat?x=stream", true)]
#[case::plain("https://api.example.com/v1/chat", false)]
#[case::uppercase("https://api.example.com/v1/STREAM", false)]
fn is_url_streaming_reads_the_target_text(#[case] target: &str, #[case] expected: bool) {
    assert_eq!(is_url_streaming(target), expected);
}

#[rstest]
#[case::default_base("https://openrouter.ai/api/v1", "https://openrouter.ai/api")]
#[case::slash_then_v1("https://x/v1/", "https://x")]
#[case::double_slash("https://x/v1//", "https://x/v1/")]
#[case::plain("https://x", "https://x")]
#[case::v1_only("https://x/v1", "https://x")]
#[case::v11("https://x/v11", "https://x/v11")]
fn openrouter_api_root_strips_one_slash_and_one_v1(#[case] base: &str, #[case] expected: &str) {
    assert_eq!(openrouter_api_root(base), expected);
}

#[tokio::test]
async fn gemini_stream_comes_from_the_target_path() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.gemini(),
        authenticated(
            "POST",
            "/gemini/v1beta/models/m:streamGenerateContent?alt=sse",
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(harness.parts.handler.calls()[0].streaming);
}

#[tokio::test]
async fn gemini_alt_sse_in_the_query_does_not_stream() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.gemini(),
        authenticated("POST", "/gemini/v1beta/models/m:generateContent?alt=sse"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(!harness.parts.handler.calls()[0].streaming);
}

#[tokio::test]
async fn cohere_stream_comes_from_the_target_path() {
    let harness = harness(&ENVIRONMENT);
    let response = send(
        harness.router(),
        authenticated("POST", "/cohere/v1/chat:stream"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(harness.parts.handler.calls()[0].streaming);
}

#[tokio::test]
async fn cohere_body_stream_flag_does_not_stream() {
    let harness = harness(&ENVIRONMENT);
    let request = with_body(
        authenticated("POST", "/cohere/v1/chat"),
        "{\"stream\": true}",
    );
    let response = send(harness.router(), request).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(!harness.parts.handler.calls()[0].streaming);
}
