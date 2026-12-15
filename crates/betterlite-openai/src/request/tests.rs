#![cfg(test)]

use rstest::rstest;
use secrecy::ExposeSecret as _;

use crate::chat::{ChatRequest, RequestError};

#[test]
fn a_null_disable_fallbacks_leaves_fallbacks_on() {
    let body = br#"{"model":"m","messages":[],"disable_fallbacks":null}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_ne!(request.disable_fallbacks, Some(true));
    let disabled = br#"{"model":"m","messages":[],"disable_fallbacks":true}"#;
    let disabled_request = ChatRequest::parse(disabled).unwrap();
    assert_eq!(disabled_request.disable_fallbacks, Some(true));
}

#[test]
fn the_category_fallback_overrides_are_read_and_never_forwarded() {
    let body = br#"{"model":"m","messages":[],"context_window_fallbacks":[{"gpt-4":["long-ctx"]}],"content_policy_fallbacks":[{"gpt-4":[{"model":"safe","messages":[]}]}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_eq!(
        serde_json::to_string(&request.context_window_fallbacks).unwrap(),
        r#"[{"gpt-4":["long-ctx"]}]"#
    );
    assert_eq!(
        serde_json::to_string(&request.content_policy_fallbacks).unwrap(),
        r#"[{"gpt-4":[{"model":"safe","messages":[]}]}]"#
    );
    let written = serde_json::to_string(&request).unwrap();
    assert!(!written.contains("context_window_fallbacks"));
    assert!(!written.contains("content_policy_fallbacks"));
    assert!(!written.contains("disable_fallbacks"));
}

#[test]
fn the_request_fallbacks_override_is_read_typed_and_never_forwarded() {
    let body = br#"{"model":"m","messages":[],"fallbacks":["a",{"b":["c"]}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_eq!(
        serde_json::to_string(&request.fallbacks).unwrap(),
        r#"["a",{"b":["c"]}]"#
    );
    assert!(
        !serde_json::to_string(&request)
            .unwrap()
            .contains("fallbacks")
    );
    let empty = ChatRequest::parse(br#"{"model":"m","messages":[],"fallbacks":[]}"#).unwrap();
    assert_eq!(empty.fallbacks, Some(Vec::new()));
    let absent = ChatRequest::parse(br#"{"model":"m","messages":[]}"#).unwrap();
    assert_eq!(absent.fallbacks, None);
    let wrong = ChatRequest::parse(br#"{"model":"m","messages":[],"fallbacks":"x"}"#).unwrap_err();
    assert!(matches!(wrong, RequestError::Body { .. }));
}

#[test]
fn a_request_api_key_is_accepted_and_returns_as_a_secret_string() {
    let (_request, parsed) =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[],"api_key":"sk-caller"}"#)
            .unwrap();
    let key = parsed.expect("the request key");
    assert_eq!(key.expose_secret(), "sk-caller");
    assert!(!format!("{key:?}").contains("sk-caller"));
    let (_absent, absent_key) =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[]}"#).unwrap();
    assert!(absent_key.is_none());
    let (_null, null_key) =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[],"api_key":null}"#).unwrap();
    assert!(null_key.is_none());
}

#[test]
fn the_request_api_key_never_stays_on_the_request() {
    let (request, _key) = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk-caller","metadata":{"a":1}}"#,
    )
    .unwrap();
    let body = serde_json::to_string(&request).unwrap();
    assert!(!body.contains("sk-caller") && !body.contains("api_key"));
    assert!(body.contains("metadata"));
    assert!(!format!("{request:?}").contains("sk-caller"));
}

#[test]
fn a_plain_parse_still_refuses_a_request_api_key() {
    let error =
        ChatRequest::parse(br#"{"model":"m","messages":[],"api_key":"sk-caller"}"#).unwrap_err();
    assert!(matches!(&error, RequestError::Unsupported { name } if name == "api_key"));
    assert!(!error.to_string().contains("sk-caller"));
}

#[test]
fn a_non_string_api_key_is_refused_by_name() {
    let error =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[],"api_key":5}"#).unwrap_err();
    assert!(matches!(error, RequestError::FieldType { name } if name == "api_key"));
    assert!(error.to_string().contains("api_key"));
}
#[test]
fn a_tag_filtering_flag_is_consumed_and_never_forwarded() {
    let body = br#"{"model":"m","messages":[],"enable_tag_filtering":true}"#;
    let request = ChatRequest::parse(body).unwrap();
    let written = serde_json::to_string(&request).unwrap();
    assert!(!written.contains("enable_tag_filtering"), "{written}");
    let null = ChatRequest::parse(br#"{"model":"m","messages":[],"enable_tag_filtering":null}"#);
    null.unwrap();
}

#[test]
fn a_non_boolean_tag_filtering_flag_is_refused_by_name() {
    let error = ChatRequest::parse(br#"{"model":"m","messages":[],"enable_tag_filtering":"yes"}"#)
        .unwrap_err();
    assert!(matches!(&error, RequestError::FieldType { name } if *name == "enable_tag_filtering"));
    assert!(error.to_string().contains("enable_tag_filtering"));
}

#[test]
fn parse_with_api_key_consumes_the_tag_filtering_flag_too() {
    let (request, key) = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk-caller","enable_tag_filtering":false}"#,
    )
    .unwrap();
    assert!(key.is_some());
    let written = serde_json::to_string(&request).unwrap();
    assert!(!written.contains("enable_tag_filtering"), "{written}");
}

#[rstest]
#[case("api_base")]
#[case("base_url")]
fn a_request_destination_stays_refused(#[case] name: &str) {
    let body = format!(r#"{{"model":"m","messages":[],"{name}":"https://caller.example/v1"}}"#);
    let error = ChatRequest::parse(body.as_bytes()).unwrap_err();
    assert!(matches!(error, RequestError::Unsupported { name: refused } if refused == name));
}

#[test]
fn extra_headers_stay_in_the_passthrough() {
    let body = br#"{"model":"m","messages":[],"extra_headers":{"x-trace":"1"}}"#;
    let request = ChatRequest::parse(body).unwrap();
    let stored = request
        .passthrough
        .get("extra_headers")
        .expect("the key stays in the passthrough");
    assert_eq!(
        stored.get("x-trace").and_then(|value| value.as_str()),
        Some("1")
    );
    let null = ChatRequest::parse(br#"{"model":"m","messages":[],"extra_headers":null}"#).unwrap();
    assert!(null.extra_headers().unwrap().is_none());
    assert!(null.supplied_headers().unwrap().is_none());
    assert_non_object_headers_are_refused();
    let destination = ChatRequest::parse(
        br#"{"model":"m","messages":[],"api_base":"https://caller.example/v1"}"#,
    )
    .unwrap_err();
    assert!(matches!(&destination, RequestError::Unsupported { name } if name == "api_base"));
    assert_supplied_headers_merge();
}

fn assert_non_object_headers_are_refused() {
    let number =
        ChatRequest::parse(br#"{"model":"m","messages":[],"extra_headers":5}"#).unwrap_err();
    assert!(matches!(number, RequestError::Body { .. }));
    let keyed = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk","extra_headers":5}"#,
    )
    .unwrap_err();
    assert!(matches!(keyed, RequestError::Body { .. }));
    let body_headers =
        ChatRequest::parse(br#"{"model":"m","messages":[],"headers":5}"#).unwrap_err();
    assert!(matches!(body_headers, RequestError::Body { .. }));
    let keyed_headers = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk","headers":5}"#,
    )
    .unwrap_err();
    assert!(matches!(keyed_headers, RequestError::Body { .. }));
}

fn assert_supplied_headers_merge() {
    let merged = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-shared":"from-headers","x-body":"body"},"extra_headers":{"x-shared":"from-extra","x-extra":"extra"}}"#,
    )
    .unwrap();
    let supplied = merged.supplied_headers().unwrap().expect("both maps merge");
    assert_eq!(
        supplied.get("x-shared").map(String::as_str),
        Some("from-extra")
    );
    assert_eq!(supplied.get("x-body").map(String::as_str), Some("body"));
    assert_eq!(supplied.get("x-extra").map(String::as_str), Some("extra"));
    let headers_only =
        ChatRequest::parse(br#"{"model":"m","messages":[],"headers":{"x-shared":"body"}}"#)
            .unwrap();
    assert_eq!(
        headers_only
            .supplied_headers()
            .unwrap()
            .and_then(|headers| headers.get("x-shared").cloned()),
        Some(String::from("body"))
    );
    let null_headers = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":null,"extra_headers":{"x":"1"}}"#,
    )
    .unwrap();
    assert_eq!(
        null_headers
            .supplied_headers()
            .unwrap()
            .and_then(|headers| headers.get("x").cloned()),
        Some(String::from("1"))
    );
}
