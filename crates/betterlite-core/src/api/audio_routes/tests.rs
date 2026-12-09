#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::{SpeechRequestError, decode_speech_request};
use crate::api::api_boundaries::ApiLimits;

fn limits(max_json_bytes: usize) -> ApiLimits {
    ApiLimits {
        max_json_bytes,
        max_event_bytes: 1024 * 1024,
        max_items: 64 * 1024,
    }
}

#[test]
fn decodes_the_speech_object() {
    let decoded = decode_speech_request(
        br#"{"model":"tts","input":"hello","voice":"alloy","speed":1.25}"#,
        &ApiLimits::default(),
    )
    .expect("the speech body decodes");
    let expected: JsonObject =
        serde_json::from_str(r#"{"model":"tts","input":"hello","voice":"alloy","speed":1.25}"#)
            .expect("the expected object");
    assert_eq!(decoded, expected);
    assert_eq!(decoded.get("input"), Some(&Json::Text("hello".to_owned())));
}

#[test]
fn refuses_bodies_over_the_limit() {
    let body = br#"{"input":"hello"}"#;
    decode_speech_request(body, &limits(body.len())).expect("a body at the limit decodes");
    let error = decode_speech_request(body, &limits(body.len() - 1)).expect_err("over the limit");
    assert!(matches!(error, SpeechRequestError::TooLarge { limit } if limit == body.len() - 1));
}

#[test]
fn refuses_malformed_json() {
    let error = decode_speech_request(b"{", &ApiLimits::default()).expect_err("malformed");
    assert!(matches!(error, SpeechRequestError::Json { .. }));
}

#[rstest]
#[case::null(b"null".as_slice())]
#[case::boolean(b"true".as_slice())]
#[case::number(b"1".as_slice())]
#[case::text(b"\"text\"".as_slice())]
#[case::array(b"[]".as_slice())]
#[case::array_of_objects(b"[{\"input\":\"hello\"}]".as_slice())]
fn refuses_non_objects(#[case] body: &[u8]) {
    let error = decode_speech_request(body, &ApiLimits::default()).expect_err("not an object");
    assert!(matches!(error, SpeechRequestError::Json { .. }));
}

#[test]
fn refuses_bytes_that_are_not_utf8() {
    let mut body = br#"{"input":""#.to_vec();
    body.push(0xFF);
    body.push(b'"');
    body.push(b'}');
    let error = decode_speech_request(&body, &ApiLimits::default()).expect_err("invalid UTF-8");
    assert!(matches!(error, SpeechRequestError::Json { .. }));
}
