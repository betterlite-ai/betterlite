#![cfg(test)]

use axum::http::HeaderValue;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::BasicAuthError;
use super::gateway_key;

fn basic(credential: &str) -> HeaderValue {
    HeaderValue::from_str(&format!("Basic {}", STANDARD.encode(credential.as_bytes())))
        .expect("the header value builds")
}

#[test]
fn gateway_key_takes_the_piece_after_the_first_colon() {
    let header = basic("pk-lf:sk-lf-123");
    assert_eq!(
        gateway_key(Some(&header)).expect("the key parses"),
        "sk-lf-123"
    );
}

#[test]
fn gateway_key_keeps_only_the_second_piece() {
    let header = basic("pk:sk:extra");
    assert_eq!(gateway_key(Some(&header)).expect("the key parses"), "sk");
}

#[test]
fn gateway_key_decodes_a_value_without_the_basic_prefix() {
    let header = HeaderValue::from_str(&STANDARD.encode("pk:sk")).expect("the header value builds");
    assert_eq!(gateway_key(Some(&header)).expect("the key parses"), "sk");
}

#[test]
fn gateway_key_removes_every_basic_prefix() {
    let header = HeaderValue::from_str(&format!("Basic Basic {}", STANDARD.encode("pk:sk")))
        .expect("the header value builds");
    assert_eq!(gateway_key(Some(&header)).expect("the key parses"), "sk");
}

#[test]
fn gateway_key_without_a_colon_is_an_error() {
    let header = basic("pk-lf");
    let error = gateway_key(Some(&header)).expect_err("the value has no key");
    assert!(matches!(error, BasicAuthError::NoKey));
}

#[test]
fn gateway_key_on_an_empty_value_is_an_error() {
    let header = HeaderValue::from_static("");
    let error = gateway_key(Some(&header)).expect_err("the value has no key");
    assert!(matches!(error, BasicAuthError::NoKey));
}

#[test]
fn gateway_key_requires_the_header() {
    let error = gateway_key(None).expect_err("the header is required");
    assert!(matches!(error, BasicAuthError::Missing));
}

#[test]
fn gateway_key_rejects_a_value_that_is_not_base64() {
    let header = HeaderValue::from_static("Basic not base64!");
    let error = gateway_key(Some(&header)).expect_err("the value is not base64");
    assert!(matches!(error, BasicAuthError::Decode(_)));
}

#[test]
fn gateway_key_rejects_an_encoded_value_that_is_not_utf8() {
    let encoded = STANDARD.encode([0xff_u8, b':', b'x']);
    let header =
        HeaderValue::from_str(&format!("Basic {encoded}")).expect("the header value builds");
    let error = gateway_key(Some(&header)).expect_err("the value is not UTF-8");
    assert!(matches!(error, BasicAuthError::Utf8(_)));
}

#[test]
fn gateway_key_rejects_a_header_that_is_not_text() {
    let header = HeaderValue::from_bytes(b"Basic \xfa").expect("the header value builds");
    let error = gateway_key(Some(&header)).expect_err("the value is not text");
    assert!(matches!(error, BasicAuthError::Text(_)));
}
