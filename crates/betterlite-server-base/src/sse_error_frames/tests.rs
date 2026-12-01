#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException};
use rstest::rstest;

use super::{
    ErrorFields, SseFailure, exception_detail_parts, exception_from_sse, sse_error_frames,
    sse_error_payload,
};

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("valid JSON fixture")
}

fn fields(text: &str) -> ErrorFields {
    serde_json::from_str(text).expect("valid fields fixture")
}

fn failure(text: &str) -> SseFailure {
    serde_json::from_str(text).expect("valid failure fixture")
}

fn object(fields: ErrorFields) -> JsonValue {
    JsonValue::Object(fields.into_iter().collect())
}

#[rstest]
#[case::plain_string(r#""blocked by a guardrail""#, "blocked by a guardrail", None)]
#[case::flat_error(
    r#"{"error": "the model is unavailable", "detail": "kept"}"#,
    "the model is unavailable",
    Some(r#"{"error": "the model is unavailable", "detail": "kept"}"#)
)]
#[case::nested_error_message(
    r#"{"error": {"message": "nested message", "type": "bad"}}"#,
    "nested message",
    Some(r#"{"error": {"message": "nested message", "type": "bad"}}"#)
)]
#[case::top_level_message(
    r#"{"message": "top level", "other": 1}"#,
    "top level",
    Some(r#"{"message": "top level", "other": 1}"#)
)]
#[case::object_without_a_message("{}", "{}", Some("{}"))]
#[case::number_text("7", "7", None)]
fn exception_detail_parts_reads_the_four_shapes_and_the_json_text_fallback(
    #[case] detail: &str,
    #[case] message: &str,
    #[case] structured: Option<&str>,
) {
    let expected = structured.map(fields);
    assert_eq!(
        exception_detail_parts(&json(detail)),
        (message.to_owned(), expected)
    );
}

#[rstest]
#[case::status_code_wins(r#"{"status_code": 418, "code": "401"}"#, 418)]
#[case::code_is_the_fallback(r#"{"code": "429"}"#, 429)]
#[case::code_keeps_leading_zeros(r#"{"code": "0401"}"#, 401)]
#[case::empty_code(r#"{"code": ""}"#, 500)]
#[case::non_numeric_code(r#"{"code": "teapot"}"#, 500)]
#[case::code_beyond_a_status(r#"{"code": "70000"}"#, 500)]
#[case::no_status_at_all("{}", 500)]
fn sse_error_payload_resolves_the_status(#[case] body: &str, #[case] status: u16) {
    let (resolved, payload) = sse_error_payload(&failure(body));
    assert_eq!(resolved, status);
    assert_eq!(
        payload.get("code"),
        Some(&JsonValue::String(status.to_string()))
    );
}

#[rstest]
#[case::carried_type(
    r#"{"status_code": 401, "error_type": "custom_error"}"#,
    "custom_error"
)]
#[case::stringified_none(
    r#"{"status_code": 401, "error_type": "None"}"#,
    "authentication_error"
)]
#[case::unauthorized(r#"{"status_code": 401}"#, "authentication_error")]
#[case::forbidden(r#"{"status_code": 403}"#, "permission_error")]
#[case::rate_limited(r#"{"status_code": 429}"#, "rate_limit_error")]
#[case::client_error(r#"{"status_code": 400}"#, "invalid_request_error")]
#[case::server_error(r#"{"status_code": 500}"#, "internal_server_error")]
fn sse_error_payload_resolves_the_type(#[case] body: &str, #[case] error_type: &str) {
    let (_, payload) = sse_error_payload(&failure(body));
    assert_eq!(
        payload.get("type"),
        Some(&JsonValue::String(error_type.to_owned()))
    );
}

#[rstest]
#[case::carried_param(r#"{"param": "messages"}"#, Some("messages"))]
#[case::stringified_none(r#"{"param": "None"}"#, None)]
#[case::missing_param("{}", None)]
fn sse_error_payload_resolves_the_param(#[case] body: &str, #[case] param: Option<&str>) {
    let (_, payload) = sse_error_payload(&failure(body));
    let expected = param.map_or(JsonValue::Null, |text| JsonValue::String(text.to_owned()));
    assert_eq!(payload.get("param"), Some(&expected));
}

#[test]
fn sse_error_payload_defaults_a_missing_detail_message() {
    let (_, payload) = sse_error_payload(&failure(r#"{"status_code": 500}"#));
    assert_eq!(
        payload.get("message"),
        Some(&JsonValue::String(String::from(
            "Error processing stream start"
        )))
    );
}

#[test]
fn sse_error_payload_uses_the_detail_message() {
    let (_, payload) = sse_error_payload(&failure(r#"{"detail": "upstream refused"}"#));
    assert_eq!(
        payload.get("message"),
        Some(&JsonValue::String(String::from("upstream refused")))
    );
}

#[rstest]
#[case::existing_fields_only(
    r#"{"provider_specific_fields": {"provider": "openai", "code": "keep"}}"#,
    Some(r#"{"provider": "openai", "code": "keep"}"#)
)]
#[case::structured_overrides_existing(
    r#"{"detail": {"error": "blocked", "code": "guardrail"}, "provider_specific_fields": {"code": "provider", "extra": 1}}"#,
    Some(r#"{"code": "guardrail", "extra": 1, "error": "blocked"}"#)
)]
#[case::string_detail_keeps_the_existing_fields(
    r#"{"detail": "blocked", "provider_specific_fields": {"provider": "openai"}}"#,
    Some(r#"{"provider": "openai"}"#)
)]
#[case::empty_detail_and_fields_add_nothing(
    r#"{"detail": {}, "provider_specific_fields": {}}"#,
    None
)]
#[case::no_fields_at_all(r#"{"status_code": 500}"#, None)]
fn sse_error_payload_merges_the_provider_specific_fields(
    #[case] body: &str,
    #[case] merged: Option<&str>,
) {
    let (_, payload) = sse_error_payload(&failure(body));
    let expected = merged.map(|text| object(fields(text)));
    assert_eq!(payload.get("provider_specific_fields"), expected.as_ref());
}

fn exception(code: &str, error_type: &str, message: &str) -> ProxyException {
    ProxyException {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: Some(String::from("model")),
        code: code.to_owned(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    }
}

#[test]
fn proxy_exception_into_failure_carries_code_type_param_and_message() {
    let converted = SseFailure::from(&exception("418", "teapot_error", "short and stout"));
    assert_eq!(converted.status_code, Some(418));
    assert_eq!(converted.code.as_deref(), Some("418"));
    assert_eq!(converted.error_type.as_deref(), Some("teapot_error"));
    assert_eq!(converted.param.as_deref(), Some("model"));
    assert_eq!(
        converted.detail.as_deref(),
        Some(&JsonValue::String(String::from("short and stout")))
    );
}

#[test]
fn proxy_exception_into_failure_leaves_an_empty_provider_map_as_none() {
    let converted = SseFailure::from(&exception("500", "internal_server_error", "boom"));
    assert_eq!(converted.provider_specific_fields, None);
}

#[test]
fn proxy_exception_into_failure_keeps_a_non_empty_provider_map_in_the_payload() {
    let mut source = exception("429", "rate_limit_error", "slow down");
    source.provider_specific_fields.insert(
        String::from("provider"),
        JsonValue::String(String::from("openai")),
    );
    let converted = SseFailure::from(&source);
    let (_, payload) = sse_error_payload(&converted);
    assert_eq!(
        payload.get("provider_specific_fields"),
        Some(&object(fields(r#"{"provider": "openai"}"#)))
    );
}

#[test]
fn proxy_exception_from_failure_takes_the_code_from_code() {
    let rebuilt = exception_from_sse(
        &failure(r#"{"status_code": 418, "code": "429", "param": "model"}"#),
        "internal_server_error",
        ExceptionCode::Absent,
    );
    assert_eq!(rebuilt.code, "429");
    assert_eq!(rebuilt.param.as_deref(), Some("model"));
}

#[test]
fn proxy_exception_from_failure_takes_the_code_from_status_code() {
    let rebuilt = exception_from_sse(
        &failure(r#"{"status_code": 503}"#),
        "internal_server_error",
        ExceptionCode::Status(500),
    );
    assert_eq!(rebuilt.code, "503");
}

#[test]
fn proxy_exception_from_failure_takes_the_carried_type() {
    let rebuilt = exception_from_sse(
        &failure(r#"{"status_code": 429, "error_type": "custom_error"}"#),
        "internal_server_error",
        ExceptionCode::Absent,
    );
    assert_eq!(rebuilt.error_type, "custom_error");
}

#[test]
fn proxy_exception_from_failure_falls_back_to_the_given_code() {
    let rebuilt = exception_from_sse(
        &failure("{}"),
        "internal_server_error",
        ExceptionCode::Absent,
    );
    assert_eq!(rebuilt.code, "None");
    let explicit_status = exception_from_sse(
        &failure("{}"),
        "internal_server_error",
        ExceptionCode::Status(500),
    );
    assert_eq!(explicit_status.code, "500");
}

#[test]
fn proxy_exception_from_failure_falls_back_to_the_given_type() {
    let rebuilt = exception_from_sse(
        &failure(r#"{"status_code": 500}"#),
        "internal_server_error",
        ExceptionCode::Absent,
    );
    assert_eq!(rebuilt.error_type, "internal_server_error");
    assert_eq!(rebuilt.code, "500");
}

#[test]
fn proxy_exception_from_failure_reads_the_message_from_a_detail_object() {
    let rebuilt = exception_from_sse(
        &failure(r#"{"detail": {"error": {"message": "nested failure"}}}"#),
        "internal_server_error",
        ExceptionCode::Absent,
    );
    assert_eq!(rebuilt.message, "nested failure");
}

#[test]
fn sse_error_frames_end_with_the_error_frame_then_done() {
    let error = fields(
        r#"{"code": "429", "message": "slow down", "param": null, "type": "rate_limit_error"}"#,
    );
    assert_eq!(
        sse_error_frames(&error),
        [
            String::from(
                "data: {\"error\":{\"code\":\"429\",\"message\":\"slow down\",\"param\":null,\"type\":\"rate_limit_error\"}}\n\n"
            ),
            String::from("data: [DONE]\n\n"),
        ]
    );
}
