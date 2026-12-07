#![cfg(test)]

use betterlite_core::api::responses_create::error::CreateFailure;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::response_input::ResponsesInput;

use super::{CallPayload, ErrorPayload};

#[test]
fn request_plain_call_binds_the_named_parameters() {
    let call = CallPayload::read(
        r#"{"request":{"input":"hello","model":"gpt-4o","temperature":0.2,"stream":true},"trusted":{}}"#,
    )
    .unwrap();
    assert_eq!(call.model, "gpt-4o");
    assert_eq!(call.input, ResponsesInput::Text(String::from("hello")));
    assert_eq!(call.temperature, Some(0.2_f64));
    assert_eq!(call.stream, Some(true));
}

#[test]
fn request_trusted_flags_land_in_the_kwargs() {
    let call = CallPayload::read(
        r#"{"request":{"input":"hello","model":"gpt-4o"},"trusted":{"_skip_mcp_handler":true,"_require_encrypted_task_support":true,"use_chat_completions_api":"yes"}}"#,
    )
    .unwrap();
    assert_eq!(
        call.kwargs.get("_skip_mcp_handler"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        call.kwargs.get("_require_encrypted_task_support"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        call.kwargs.get("use_chat_completions_api"),
        Some(&JsonValue::Text(String::from("yes")))
    );
    assert!(!call.kwargs.contains_key("input"));
}

#[test]
fn request_null_optionals_keep_their_defaults() {
    let call = CallPayload::read(
        r#"{"request":{"input":"hi","model":"gpt-4o","stream":null,"tools":null},"trusted":{}}"#,
    )
    .unwrap();
    assert_eq!(call.stream, None);
    assert!(call.tools.is_none());
}

#[test]
fn error_payload_carries_the_native_keys() {
    let failure = CreateFailure {
        class: "AuthenticationError",
        status: 401,
        kind: None,
        param: None,
        code: None,
        message: String::from("bad key"),
    };
    let payload = ErrorPayload::from_create(&failure, "openai", "gpt-4o");
    assert_eq!(payload.kind, "AuthenticationError");
    assert_eq!(payload.status_code, Some(401));
    assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
    assert_eq!(payload.model.as_deref(), Some("gpt-4o"));
    let encoded = serde_json::to_string(&payload).unwrap();
    assert!(encoded.contains("\"type\":\"AuthenticationError\""));
    assert!(encoded.contains("\"message\":\"bad key\""));
    assert!(encoded.contains("\"status_code\":401"));
}

#[test]
fn error_payload_from_a_message_names_the_provider() {
    let payload = ErrorPayload::from_message(
        "APIConnectionError",
        String::from("the stream ended"),
        500,
        "openai",
        "gpt-4o",
    );
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(payload.status_code, Some(500));
    assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
}
