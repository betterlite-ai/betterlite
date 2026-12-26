#![cfg(test)]

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::operation::video_generation::Job;
use betterlite_http_fixture::error::FixtureError;
use rstest::rstest;

use super::{DEFAULTS, hinted, recorded, recorded_call};
use crate::api::video_content_remix_routes::tests::{
    MASTER, VIDEO, captured, fixture, request, send,
};
use crate::api::video_routes::{MultipartError, multipart as decode_multipart};

const BOUNDARY: &str = "video-boundary";
// OpenAI chooses a default filename for buffered uploads, even when the route kept the original name.
const NAMED_PART: &str = "name=\"input_reference\"; filename=\"input_reference.png\"\r\nContent-Type: image/png\r\n\r\nframe\r\n";

fn multipart(reference: &str) -> Request<Body> {
    let body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nnew\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"input_reference\"{reference}\r\n--{BOUNDARY}--\r\n"
    );
    Request::builder()
        .method(Method::POST)
        .uri("/v1/videos")
        .header("authorization", MASTER)
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap()
}

#[rstest]
#[case::named_file(
    multipart("; filename=\"ref.png\"\r\nContent-Type: image/png\r\n\r\nframe"),
    Some(NAMED_PART)
)]
#[case::empty_upload(
    multipart("; filename=\"\"\r\nContent-Type: application/octet-stream\r\n\r\n"),
    None
)]
#[case::json_body(
    request(
        Method::POST,
        "/videos",
        r#"{"prompt":"new","seconds":"8","size":"720x1280"}"#
    ),
    Some("name=\"size\"\r\n\r\n720x1280\r\n")
)]
#[tokio::test]
async fn provider_parts(#[case] input: Request<Body>, #[case] part: Option<&str>) {
    let (app, server) = fixture("200 OK", VIDEO, DEFAULTS);
    send(app, input, StatusCode::OK).await;
    let upstream = captured(server).await.unwrap();
    assert_eq!(upstream.line, "POST /videos HTTP/1.1");
    assert!(upstream.body.contains("name=\"prompt\"\r\n\r\nnew\r\n"));
    if let Some(expected) = part {
        assert!(upstream.body.contains(expected), "{}", upstream.body);
    }
    let uploaded = part == Some(NAMED_PART);
    assert_eq!(upstream.body.contains("input_reference"), uploaded);
}

#[rstest]
#[case::json_text(
    request(
        Method::POST,
        "/videos",
        r#"{"prompt":"new","input_reference":"file_lake"}"#
    ),
    r#""file_lake""#
)]
#[case::json_mapping(
    request(
        Method::POST,
        "/v1/videos",
        r#"{"prompt":"new","input_reference":{"file_id":"file_lake"}}"#
    ),
    r#"{"file_id":"file_lake"}"#
)]
#[case::form_text(multipart("\r\n\r\nfile_lake"), r#""file_lake""#)]
#[case::urlencoded(
    Request::builder()
        .method(Method::POST)
        .uri("/videos")
        .header("authorization", MASTER)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("prompt=new&input_reference=file%2Blake"))
        .unwrap(),
    r#""file+lake""#
)]
#[case::empty_text(multipart("\r\n\r\n"), r#""""#)]
#[tokio::test]
async fn decoded_reference(#[case] input: Request<Body>, #[case] reference: &str) {
    let (job, fields) = recorded(input).await;
    let expected: JsonValue = serde_json::from_str(reference).unwrap();
    assert_eq!(job, Job::Generation);
    assert_eq!(fields.get("input_reference"), Some(&expected));
}

#[rstest]
#[case::no_body_hint(r#"{"prompt":"new"}"#, None)]
#[case::body_hint(r#"{"prompt":"new","custom_llm_provider":"openai"}"#, Some("openai"))]
#[tokio::test]
async fn provider_from_body_only(#[case] body: &str, #[case] expected: Option<&str>) {
    let input = hinted(
        Method::POST,
        "/videos?custom_llm_provider=query",
        Some("header"),
        body,
    );
    let (job, fields) = recorded(input).await;
    assert_eq!(job, Job::Generation);
    let provider = fields
        .get("custom_llm_provider")
        .map(|value| value.as_str().unwrap());
    assert_eq!(provider, expected);
}

#[rstest]
#[case::named_empty("ref.png", "")]
#[case::unnamed("", "image")]
#[case::named("photo.jpg", "image")]
#[tokio::test]
async fn file_replaces_text(#[case] name: &str, #[case] bytes: &str) {
    let input = multipart(&format!(
        "\r\n\r\nstale\r\n--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"input_reference\"; filename=\"{name}\"\r\nContent-Type: image/jpeg\r\n\r\n{bytes}"
    ));
    let (job, args) = recorded_call(input).await;
    assert_eq!(job, Job::Generation);
    assert!(!args.fields.contains_key("input_reference"));
    assert_eq!(args.uploads.len(), 1);
    let upload = args.uploads.first().unwrap();
    assert_eq!(upload.field, "input_reference");
    assert_eq!(upload.filename, name);
    assert_eq!(upload.content_type.as_deref(), Some("image/jpeg"));
    assert_eq!(upload.bytes, bytes.as_bytes());
}

#[tokio::test]
async fn selects_last_reference_file() {
    let input = multipart(&format!(
        "; filename=\"first.png\"\r\n\r\nold\r\n--{BOUNDARY}\r\n\
        Content-Disposition: form-data; name=\"input_reference\"; filename=\"last.png\"\r\n\r\n"
    ));
    let (job, args) = recorded_call(input).await;
    assert_eq!(job, Job::Generation);
    assert_eq!(args.fields.get("prompt").unwrap(), "new");
    assert_eq!(args.uploads.len(), 1);
    let upload = args.uploads.first().unwrap();
    assert_eq!(upload.filename, "last.png");
    assert!(upload.bytes.is_empty());
}

#[tokio::test]
async fn rejects_unexpected_upload() {
    let input = multipart(&format!(
        "; filename=\"ref.png\"\r\n\r\nframe\r\n--{BOUNDARY}\r\n\
        Content-Disposition: form-data; name=\"preview\"; filename=\"other.png\"\r\n\r\nextra"
    ));
    let (app, server) = fixture("200 OK", VIDEO, DEFAULTS);
    let (_, bytes) = send(app, input, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(bytes.as_ref(), br#"{"detail":"unexpected upload preview"}"#);
    assert!(matches!(
        captured(server).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn empty_file_input_is_absent() {
    let (job, fields) = recorded(multipart("; filename=\"\"\r\n\r\n")).await;
    assert_eq!(job, Job::Generation);
    assert!(!fields.contains_key("input_reference"));
}

#[rstest]
#[case::invalid_body(b"no boundary", RequestBodyError::UndecodedForm)]
#[case::invalid_metadata(
    b"--b\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{\r\n--b--\r\n",
    RequestBodyError::InvalidFormMetadata
)]
fn malformed_form(#[case] body: &[u8], #[case] expected: RequestBodyError) {
    let result = decode_multipart("multipart/form-data; boundary=b", body);
    assert_eq!(result.unwrap_err(), MultipartError::Body(expected));
}
