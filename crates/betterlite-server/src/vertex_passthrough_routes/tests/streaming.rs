use axum::http::StatusCode;
use rstest::rstest;

use super::support::{Fakes, call_authed, request_with_body};

const RAW: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:rawPredict";
const STREAM_RAW: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:streamRawPredict";
const GENERATE: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent";

#[rstest]
#[case::raw_streaming(RAW, r#"{"stream": true}"#, true)]
#[case::stream_raw_streaming(STREAM_RAW, r#"{"stream": true}"#, true)]
#[case::raw_not_streaming(RAW, r#"{"stream": false}"#, false)]
#[case::stream_raw_not_streaming(STREAM_RAW, r#"{"stream": false}"#, false)]
#[tokio::test]
async fn a_body_stream_true_streams_only_for_the_predict_routes(
    #[case] uri: &str,
    #[case] body: &str,
    #[case] streaming: bool,
) {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request_with_body("POST", uri, body)).await;
    assert_eq!(response.status(), StatusCode::OK, "{uri} {body}");
    let seen = &fakes.relay.seen()[0];
    assert_eq!(seen.is_streaming, streaming, "{uri} {body}");
    assert_eq!(seen.target.ends_with("?alt=sse"), streaming, "{uri} {body}");
    assert_eq!(seen.body, body, "{uri} {body}");
}

#[tokio::test]
async fn a_non_post_request_never_streams_the_predict_routes() {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request_with_body("GET", RAW, r#"{"stream": true}"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!fakes.relay.seen()[0].is_streaming);
}

#[rstest]
#[case::stream_generate_content(
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:streamGenerateContent",
    true
)]
#[case::project_named_stream(
    "/vertex_ai/v1/projects/stream-project/locations/us-central1/publishers/google/models/m:generateContent",
    true
)]
#[case::generate_content(GENERATE, false)]
#[tokio::test]
async fn the_target_text_decides_for_every_other_route(
    #[case] path: &str,
    #[case] streaming: bool,
) {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request_with_body("POST", path, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let seen = &fakes.relay.seen()[0];
    assert_eq!(seen.is_streaming, streaming, "{path}");
    assert_eq!(seen.target.ends_with("?alt=sse"), streaming, "{path}");
}

#[tokio::test]
async fn an_unreadable_predict_body_is_the_body_error() {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request_with_body("POST", RAW, "not json")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(fakes.relay.seen().is_empty());
}
