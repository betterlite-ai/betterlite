#![cfg(test)]

use rstest::rstest;

use crate::api::api_boundaries::ApiLimits;

use super::{ImageRouteBodyError, decode_image_routes};

#[test]
fn image_routes_decoder_accepts_an_object() {
    let decoded = decode_image_routes(br#"{"prompt":"cat","model":"image-model"}"#, &limits())
        .expect("an object body");
    assert_eq!(
        decoded.get("prompt").and_then(|value| value.as_str()),
        Some("cat")
    );
    assert_eq!(decoded.len(), 2);
}

#[test]
fn image_routes_decoder_rejects_malformed_json() {
    assert!(matches!(
        decode_image_routes(br#"{"prompt":"#, &limits()),
        Err(ImageRouteBodyError::Decode(_))
    ));
}

#[test]
fn image_routes_decoder_rejects_a_json_array() {
    assert!(matches!(
        decode_image_routes(b"[1,2]", &limits()),
        Err(ImageRouteBodyError::Decode(_))
    ));
}

#[rstest]
#[case::text(b"\"text\"".as_slice())]
#[case::number(b"3".as_slice())]
#[case::null(b"null".as_slice())]
#[case::boolean(b"true".as_slice())]
#[test]
fn image_routes_decoder_rejects_a_json_scalar(#[case] body: &[u8]) {
    assert!(
        matches!(
            decode_image_routes(body, &limits()),
            Err(ImageRouteBodyError::Decode(_))
        ),
        "{}",
        String::from_utf8(body.to_vec()).expect("ascii")
    );
}

#[test]
fn image_routes_decoder_rejects_invalid_utf8() {
    assert!(matches!(
        decode_image_routes(&[0x7b, 0xff, 0x7d], &limits()),
        Err(ImageRouteBodyError::Decode(_))
    ));
}

#[test]
fn image_routes_decoder_refuses_a_body_over_the_limit() {
    let error = decode_image_routes(br#"{"prompt":"cat"}"#, &small_limits())
        .expect_err("the body is over the limit");
    let ImageRouteBodyError::Limit(limit) = error else {
        panic!("an oversized body is a limit error");
    };
    let fields = limit.fields();
    assert_eq!(fields.status, 413);
    assert_eq!(fields.error_type, "invalid_request_error");
    assert_eq!(fields.param, "body");
    assert_eq!(fields.code, "request_too_large");
}

fn limits() -> ApiLimits {
    ApiLimits::default()
}

fn small_limits() -> ApiLimits {
    ApiLimits {
        max_json_bytes: 4,
        max_event_bytes: 0x0010_0000,
        max_items: 0x0001_0000,
    }
}
