#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use axum::body::{Body, Bytes};
use rstest::rstest;

use super::{BodyError, BodyReadError, MAX_BODY_BYTES, parse_request_body, read_request_body};

#[test]
fn a_json_object_with_nested_values_parses() {
    let parsed = parse_request_body(
        br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true,"max_tokens":12}"#,
    )
    .unwrap();
    assert_eq!(
        parsed.get("model").and_then(|value| value.as_str()),
        Some("m")
    );
    assert!(parsed.contains_key("messages"));
    assert_eq!(
        parsed.get("stream").and_then(|value| value.as_bool()),
        Some(true)
    );
}

#[rstest]
#[case::truncated(b"{")]
#[case::empty(b"")]
#[case::trailing_garbage(b"{}x")]
#[case::missing_value(b"{\"a\":}")]
#[case::trailing_comma(b"[1,]")]
#[case::byte_order_mark(b"\xef\xbb\xbf{}")]
#[case::nan(b"{\"a\":NaN}")]
#[case::infinity(b"{\"a\":Infinity}")]
fn invalid_json_is_a_json_decode_error(#[case] bytes: &[u8]) {
    let error = parse_request_body(bytes).unwrap_err();
    assert!(matches!(&error, BodyError::Json { .. }), "{error}");
    assert_eq!(error.error_type(), "JSONDecodeError");
}

#[test]
fn invalid_utf8_is_a_unicode_decode_error() {
    let error = parse_request_body(b"{\"a\":\"\xff\"}").unwrap_err();
    assert!(matches!(&error, BodyError::Utf8 { .. }), "{error}");
    assert_eq!(error.error_type(), "UnicodeDecodeError");
}

#[rstest]
#[case::array(b"[]")]
#[case::string(b"\"x\"")]
#[case::number(b"42")]
#[case::null(b"null")]
#[case::boolean(b"true")]
fn a_valid_json_value_that_is_not_an_object_is_a_value_error(#[case] bytes: &[u8]) {
    let error = parse_request_body(bytes).unwrap_err();
    assert!(matches!(&error, BodyError::NotObject), "{error}");
    assert_eq!(error.error_type(), "ValueError");
    assert_eq!(error.to_string(), "request body must be a JSON object");
}

#[test]
fn an_object_nested_past_the_json_limit_is_a_json_decode_error() {
    let open = "{\"a\":".repeat(200);
    let close = "}".repeat(200);
    let body = format!("{open}1{close}");
    let error = parse_request_body(body.as_bytes()).unwrap_err();
    assert_eq!(error.error_type(), "JSONDecodeError");
}

#[tokio::test]
async fn the_whole_request_body_is_read() {
    let bytes = read_request_body(Body::from(Bytes::from_static(b"hello")))
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), b"hello");
    let empty = read_request_body(Body::from(Bytes::new())).await.unwrap();
    assert!(empty.is_empty());
}

#[test]
fn the_body_limit_is_64_mib() {
    assert_eq!(MAX_BODY_BYTES, 64 * 1024 * 1024);
}

#[tokio::test]
async fn a_body_exactly_at_the_limit_is_read() {
    let at_limit = Bytes::from(vec![b'a'; MAX_BODY_BYTES]);
    let bytes = read_request_body(Body::from(at_limit)).await.unwrap();
    assert_eq!(bytes.len(), MAX_BODY_BYTES);
}

#[tokio::test]
async fn a_body_past_the_limit_is_too_large() {
    let oversized = Bytes::from(vec![b'a'; MAX_BODY_BYTES.saturating_add(1)]);
    let error = read_request_body(Body::from(oversized)).await.unwrap_err();
    assert!(matches!(&error, BodyReadError::TooLarge), "{error}");
    assert_eq!(error.status(), 413);
    assert_eq!(error.error_type(), "PayloadTooLarge");
}

#[rstest]
fn replays_the_endpoint_body_corpus(#[files("fuzz/corpus/endpoint_body/*")] path: PathBuf) {
    let bytes = fs::read(&path).unwrap();
    let name = path.file_stem().unwrap().to_str().unwrap();
    let (_, expected) = name.rsplit_once('~').unwrap();
    match parse_request_body(&bytes) {
        Ok(object) => {
            let encoded = serde_json::to_vec(&object).unwrap();
            assert_eq!(expected, "object", "{}", path.display());
            assert_eq!(encoded.first(), Some(&b'{'), "{}", path.display());
        }
        Err(BodyError::NotObject) => assert_eq!(expected, "not-object", "{}", path.display()),
        Err(BodyError::Utf8 { .. }) => assert_eq!(expected, "utf8", "{}", path.display()),
        Err(BodyError::Json { .. }) => assert_eq!(expected, "json", "{}", path.display()),
    }
}
