use axum::body::Body;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::RequestBodyError;

use super::super::body::BodyReadError;
use super::super::streaming::{is_streaming_body, request_is_streaming};
use super::support::{body, json, read_body, request};

#[test]
fn streaming_body_is_only_a_literal_true() {
    assert!(is_streaming_body(&json(r#"{"stream": true}"#)));
    assert!(!is_streaming_body(&json(r#"{"stream": false}"#)));
    assert!(!is_streaming_body(&json(r#"{"stream": "true"}"#)));
    assert!(!is_streaming_body(&json(r#"{"stream": 1}"#)));
    assert!(!is_streaming_body(&json(r#"[{"stream": true}]"#)));
    assert!(!is_streaming_body(&json(r#"{"model": "chat"}"#)));
}

#[tokio::test]
async fn request_is_streaming_leaves_a_non_post_body_unread() {
    let mut built = request(
        "PUT",
        "/v1/x",
        &[("content-type", "application/json")],
        body(r#"{"stream": true}"#),
    );
    assert!(!request_is_streaming(&mut built).await.unwrap());
    assert_eq!(read_body(&mut built).await, r#"{"stream": true}"#);
}

#[tokio::test]
async fn request_is_streaming_reads_the_json_flag_and_restores_the_body() {
    let mut built = request(
        "POST",
        "/v1/x",
        &[("content-type", "application/json")],
        body(r#"{"stream": true}"#),
    );
    assert!(request_is_streaming(&mut built).await.unwrap());
    assert_eq!(read_body(&mut built).await, r#"{"stream": true}"#);
}

#[tokio::test]
async fn request_is_streaming_answers_false_without_the_flag() {
    let mut built = request(
        "POST",
        "/v1/x",
        &[("content-type", "application/json")],
        body(r#"{"model": "chat"}"#),
    );
    assert!(!request_is_streaming(&mut built).await.unwrap());
}

#[tokio::test]
async fn request_is_streaming_reports_invalid_json_as_a_body_error() {
    let mut built = request(
        "POST",
        "/v1/x",
        &[("content-type", "application/json")],
        body("{not json"),
    );
    assert!(matches!(
        request_is_streaming(&mut built).await,
        Err(BodyReadError::Json(_))
    ));
}

#[tokio::test]
async fn request_is_streaming_reads_a_multipart_field_strictly() {
    let boundary = "X-BOUNDARY";
    let raw = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"stream\"\r\n\r\ntrue\r\n--{boundary}--\r\n"
    );
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let mut built = request(
        "POST",
        "/v1/x",
        &[("content-type", content_type.as_str())],
        Body::from(raw),
    );
    assert!(!request_is_streaming(&mut built).await.unwrap());
}

#[tokio::test]
async fn request_is_streaming_reports_a_body_over_the_json_limit() {
    let limit = ApiLimits::default().max_json_bytes;
    let oversized = "a".repeat(limit.saturating_add(1));
    let mut built = request(
        "POST",
        "/v1/x",
        &[("content-type", "application/json")],
        Body::from(oversized),
    );
    assert!(matches!(
        request_is_streaming(&mut built).await,
        Err(BodyReadError::Json(RequestBodyError::Limit(_)))
    ));
}

#[tokio::test]
async fn request_is_streaming_reports_a_malformed_multipart_body() {
    let mut built = request(
        "POST",
        "/v1/x",
        &[("content-type", "multipart/form-data; boundary=X")],
        body("not a form"),
    );
    assert!(matches!(
        request_is_streaming(&mut built).await,
        Err(BodyReadError::Form(_))
    ));
}
