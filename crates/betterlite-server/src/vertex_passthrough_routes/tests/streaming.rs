use axum::http::StatusCode;

use super::support::{Fakes, call_authed, request_with_body};

const RAW: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:rawPredict";
const STREAM_RAW: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:streamRawPredict";
const GENERATE: &str =
    "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:generateContent";

#[tokio::test]
async fn a_body_stream_true_streams_only_for_the_predict_routes() {
    for (uri, body, streaming) in [
        (RAW, r#"{"stream": true}"#, true),
        (STREAM_RAW, r#"{"stream": true}"#, true),
        (RAW, r#"{"stream": false}"#, false),
        (STREAM_RAW, r#"{"stream": false}"#, false),
    ] {
        let fakes = Fakes::new();
        let response = call_authed(&fakes, request_with_body("POST", uri, body)).await;
        assert_eq!(response.status(), StatusCode::OK, "{uri} {body}");
        let seen = &fakes.relay.seen()[0];
        assert_eq!(seen.is_streaming, streaming, "{uri} {body}");
        assert_eq!(seen.target.ends_with("?alt=sse"), streaming, "{uri} {body}");
        assert_eq!(seen.body, body, "{uri} {body}");
    }
}

#[tokio::test]
async fn a_non_post_request_never_streams_the_predict_routes() {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request_with_body("GET", RAW, r#"{"stream": true}"#)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!fakes.relay.seen()[0].is_streaming);
}

#[tokio::test]
async fn the_target_text_decides_for_every_other_route() {
    for (path, streaming) in [
        (
            "/vertex_ai/v1/projects/p/locations/us-central1/publishers/google/models/m:streamGenerateContent",
            true,
        ),
        (
            "/vertex_ai/v1/projects/stream-project/locations/us-central1/publishers/google/models/m:generateContent",
            true,
        ),
        (GENERATE, false),
    ] {
        let fakes = Fakes::new();
        let response = call_authed(&fakes, request_with_body("POST", path, "{}")).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let seen = &fakes.relay.seen()[0];
        assert_eq!(seen.is_streaming, streaming, "{path}");
        assert_eq!(seen.target.ends_with("?alt=sse"), streaming, "{path}");
    }
}

#[tokio::test]
async fn an_unreadable_predict_body_is_the_body_error() {
    let fakes = Fakes::new();
    let response = call_authed(&fakes, request_with_body("POST", RAW, "not json")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(fakes.relay.seen().is_empty());
}
