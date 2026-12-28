#![cfg(test)]
use super::{Failure, classify, payload_text};
use crate::completion::setup::redactor;
use betterlite_core::api::interactions::create::error::operation::{
    ClassScope, OperationFailure as _,
};
use betterlite_core::api::responses_transform::request::to_responses_request;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_sdk::call_wrapper::error::class_name;
use pyo3::Python;
use pyo3::exceptions::PyValueError;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;

#[test]
fn request_bridge() {
    let extra = Params::from([
        (
            "api_base".to_owned(),
            JsonValue::Text("https://example.test".to_owned()),
        ),
        ("stream".to_owned(), JsonValue::Bool(true)),
    ]);
    let mut call = to_responses_request("model", None, &Params::new(), &extra).unwrap();
    call.api_key = Some(SecretString::from("test-key"));
    let text = payload_text(&call).unwrap();
    let wire: BTreeMap<String, Params> = serde_json::from_str(&text).unwrap();
    let request = &wire["request"];
    assert_eq!(
        request.get("api_key"),
        Some(&JsonValue::Text("test-key".to_owned()))
    );
    assert_eq!(
        request.get("model"),
        Some(&JsonValue::Text("model".to_owned()))
    );
    assert_eq!(request.get("api_base"), extra.get("api_base"));
    assert_eq!(request.get("stream"), Some(&JsonValue::Bool(true)));
    assert!(!request.contains_key("tools"));
}

#[test]
fn error_bridge() {
    Python::initialize();
    let failure = Failure::Call(PyValueError::new_err(
        r#"{"type":"BadRequestError","message":"bad input","status_code":400}"#,
    ));
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: None,
        redactor: &redactor().unwrap(),
    };
    let class = failure.operation_class(&scope);
    assert_eq!(class_message(&class), "bad input");
    assert_eq!(class.metadata().status_code, 400);
    assert_eq!(class.metadata().model.as_deref(), Some("gpt-4o"));
}

#[test]
fn preserves_stream_fallback() {
    Python::initialize();
    let failure = Failure::Call(PyValueError::new_err(
        r#"{"type":"MidStreamFallbackError","message":"busy","status_code":429,"model":"resolved","llm_provider":"openai"}"#,
    ));
    let scope = ClassScope {
        provider: "",
        model: "gpt-4o",
        credential: None,
        redactor: &redactor().unwrap(),
    };
    let class = failure.operation_class(&scope);
    assert_eq!(class.metadata().model.as_deref(), Some("resolved"));
    assert_eq!(class.metadata().provider.as_deref(), Some("openai"));
    assert_eq!(class.metadata().status_code, 429);
    assert!(matches!(class, ErrorClass::MidStreamFallback(_)));
}

#[rstest]
#[case::configured("custom-prefix-42", "rejected REDACTED and REDACTED")]
#[case::empty("", "rejected custom-prefix-42 and custom-prefix-42")]
fn mapped_error_credentials(#[case] key: &str, #[case] expected: &str) {
    Python::initialize();
    let failure = Failure::Call(PyValueError::new_err(
        r#"{"type":"AuthenticationError","message":"rejected custom-prefix-42 and custom-prefix-42","status_code":401}"#,
    ));
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: Some(&SecretString::from(key)),
        redactor: &redactor().unwrap(),
    };
    let class = failure.operation_class(&scope);
    assert_eq!(class.metadata().status_code, 401);
    assert!(class_message(&class).contains(expected));
}

#[rstest]
#[case::not_found("NotFoundError", 400)]
#[case::authentication("AuthenticationError", 401)]
#[case::permission("PermissionDeniedError", 403)]
#[case::bad_request("BadRequestError", 422)]
#[case::unprocessable("UnprocessableEntityError", 422)]
#[case::context("ContextWindowExceededError", 400)]
#[case::policy("ContentPolicyViolationError", 400)]
#[case::service("ServiceUnavailableError", 503)]
#[case::gateway("BadGatewayError", 502)]
#[case::server("InternalServerError", 500)]
#[case::connection("APIConnectionError", 500)]
#[case::validation("APIResponseValidationError", 500)]
#[case::unsupported("UnsupportedParamsError", 400)]
#[case::timeout("Timeout", 504)]
#[case::rate_limit("RateLimitError", 429)]
#[case::api("APIError", 409)]
#[case::budget("BudgetExceededError", 422)]
#[case::schema("JSONSchemaValidationError", 500)]
#[case::guardrail("GuardrailRaisedException", 400)]
#[case::fallback("MidStreamFallbackError", 503)]
#[case::plain("Exception", 500)]
fn preserves_mapped_kind(#[case] kind: &str, #[case] status: u16) {
    Python::initialize();
    let payload =
        format!(r#"{{"type":"{kind}","message":"provider failure","status_code":{status}}}"#);
    let failure = Failure::Call(PyValueError::new_err(payload));
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: None,
        redactor: &redactor().unwrap(),
    };
    let class = failure.operation_class(&scope);
    assert_eq!(class_name(&class), kind);
    assert_eq!(class.metadata().status_code, status);
}

#[test]
fn not_found_keeps_original_status() {
    Python::initialize();
    let failure = Failure::Call(PyValueError::new_err(
        r#"{"type":"NotFoundError","message":"The model does not exist","status_code":400}"#,
    ));
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: None,
        redactor: &redactor().unwrap(),
    };
    let class = failure.operation_class(&scope);
    assert!(matches!(class, ErrorClass::NotFound(_)));
    assert_eq!(class.metadata().status_code, 400);
    assert_eq!(class_message(&class), "The model does not exist");
}

#[test]
fn rate_limit_keeps_headers() {
    Python::initialize();
    let failure = Failure::Call(PyValueError::new_err(
        r#"{"type":"RateLimitError","message":"busy","status_code":429,"headers":{"retry-after":"5"}}"#,
    ));
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: None,
        redactor: &redactor().unwrap(),
    };
    let ErrorClass::RateLimit(details) = failure.operation_class(&scope) else {
        panic!("expected rate limit");
    };
    assert_eq!(details.headers["retry-after"], "5");
}

fn classify_payload(text: &str) -> ErrorClass {
    let payload = serde_json::from_str(text).unwrap();
    let scope = ClassScope {
        provider: "openai",
        model: "gpt-4o",
        credential: None,
        redactor: &redactor().unwrap(),
    };
    classify(payload, &scope)
}

#[rstest]
#[case::default_status(
    r#"{"type":"BudgetExceededError","message":"limit reached"}"#,
    422,
    "openai"
)]
#[case::custom_status(
    r#"{"type":"BudgetExceededError","message":"limit reached","llm_provider":"azure","status_code":429}"#,
    429,
    "azure"
)]
fn budget_status(#[case] payload: &str, #[case] expected: u16, #[case] provider: &str) {
    let class = classify_payload(payload);
    assert_eq!(class_name(&class), "BudgetExceededError");
    assert_eq!(class.metadata().status_code, expected);
    assert_eq!(class.metadata().provider.as_deref(), Some(provider));
    assert_eq!(class_message(&class), "limit reached");
}

#[rstest]
#[case::default_status(r#"{"type":"GuardrailRaisedException","message":"refused"}"#, 400)]
#[case::custom_status(
    r#"{"type":"GuardrailRaisedException","message":"refused","status_code":403}"#,
    403
)]
fn guardrail_status(#[case] payload: &str, #[case] expected: u16) {
    let ErrorClass::GuardrailRaised(details) = classify_payload(payload) else {
        panic!("expected guardrail error");
    };
    assert_eq!(details.message, "refused");
    assert_eq!(details.status_code, expected);
    assert_eq!(details.guardrail_name, None);
    assert!(!details.blocked_content);
}
