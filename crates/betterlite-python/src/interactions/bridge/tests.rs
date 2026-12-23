#![cfg(test)]
use super::{Failure, payload_text};
use crate::completion::setup::redactor;
use betterlite_core::api::interactions::create::error::operation::{
    ClassScope, OperationFailure as _,
};
use betterlite_core::api::responses_transform::request::to_responses_request;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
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
fn raw_error_credentials(#[case] key: &str, #[case] expected: &str) {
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
