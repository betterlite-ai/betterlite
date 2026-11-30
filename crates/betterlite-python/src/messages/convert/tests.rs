#![cfg(test)]

use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::error::{
    MessagesNativeCallError, NativeMessagesFailure,
};
use betterlite_core::api::messages_native_call::metadata::MetadataError;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_prepare::error::MessagesPrepareError;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::api::messages_options::mock::mock_message;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::time::Duration;

use crate::messages::port::{deadline, forwarded_headers};

use super::failure::FailureContext;
use super::{
    ErrorPayload, MessagesAnswer, MessagesFailure, SessionWire, answer_of, lend_credentials,
};

const PLAIN: &str = r#"{"request":{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}],"max_tokens":16},"settings":{},"forwarded":{}}"#;

fn dispatch_input(text: &str) -> Result<MessagesDispatchInput, serde_json::Error> {
    serde_json::from_str(text)
}

fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()
}

fn context(redactor: &Redactor) -> FailureContext<'_> {
    FailureContext {
        model: "claude-sonnet-4-5",
        provider: Some("anthropic"),
        redactor,
    }
}

fn raw_class(status: u16) -> ErrorClass {
    let raw = RawException {
        model: "claude-sonnet-4-5".to_owned(),
        custom_llm_provider: "anthropic".to_owned(),
        error_str: "boom".to_owned(),
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: Some("boom".to_owned()),
        body: None,
        exception_type: "AnthropicError".to_owned(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), &redactor())
}

#[test]
fn request_plain_payload_projects_the_caller_fields() {
    let input = dispatch_input(PLAIN).unwrap();
    let request = input.request.unwrap();
    assert_eq!(request.model, "claude-sonnet-4-5");
    assert_eq!(request.max_tokens, Some(16));
    assert_eq!(request.messages.len(), 1);
    assert!(!request.stream);
    assert_eq!(request.system, None);
    assert_eq!(request.tools, None);
    assert_eq!(input.settings.default_max_tokens, 4096);
    assert!(!input.settings.use_chat_completions_url);
    assert!(!input.settings.behavior.reasoning_auto_summary);
    assert!(input.forwarded.is_empty());
}

#[test]
fn request_null_stream_and_max_tokens_take_their_defaults() {
    let text = r#"{"request":{"model":"m","messages":[],"max_tokens":null,"stream":null}}"#;
    let request = dispatch_input(text).unwrap().request.unwrap();
    assert_eq!(request.max_tokens, None);
    assert!(!request.stream);
}

#[test]
fn request_absurd_optional_values_keep_their_declared_type() {
    let text = r#"{"request":{"model":"m","messages":[],"top_p":0.5,"top_k":3,"temperature":0.0}}"#;
    let request = dispatch_input(text).unwrap().request.unwrap();
    assert_eq!(request.top_p.map(f64::to_bits), Some(0.5_f64.to_bits()));
    assert_eq!(request.top_k, Some(3_i64));
    assert_eq!(
        request.temperature.map(f64::to_bits),
        Some(0.0_f64.to_bits())
    );
}

#[test]
fn request_unknown_field_is_rejected() {
    let text = r#"{"request":{"model":"m","messages":[],"bogus":1}}"#;
    let error = dispatch_input(text).unwrap_err();
    assert!(error.to_string().contains("unknown field"));
}

#[test]
fn request_api_key_never_travels_in_the_payload() {
    let text = r#"{"request":{"model":"m","messages":[],"api_key":"sk-test"}}"#;
    let error = dispatch_input(text).unwrap_err();
    assert!(error.to_string().contains("api_key"));
}

#[test]
fn request_session_lends_its_key_when_the_request_has_none() {
    let mut input = dispatch_input(PLAIN).unwrap();
    let key = SecretString::from("sk-test");
    lend_credentials(&mut input, Some(&key));
    assert_eq!(
        input.request.unwrap().api_key.unwrap().expose_secret(),
        "sk-test"
    );
}

#[test]
fn request_lend_credentials_keeps_the_key_the_request_has() {
    let mut input = dispatch_input(PLAIN).unwrap();
    let request_key = SecretString::from("sk-request");
    input.request.as_mut().unwrap().api_key = Some(request_key);
    let key = SecretString::from("sk-session");
    lend_credentials(&mut input, Some(&key));
    assert_eq!(
        input.request.unwrap().api_key.unwrap().expose_secret(),
        "sk-request"
    );
}

#[test]
fn request_lend_credentials_leaves_a_payload_without_a_request() {
    let text = r#"{"forwarded":{"mock_response":"hi"}}"#;
    let mut input = dispatch_input(text).unwrap();
    let key = SecretString::from("sk-session");
    lend_credentials(&mut input, Some(&key));
    assert!(input.request.is_none());
    assert_eq!(input.forwarded.len(), 1);
}

#[test]
fn request_session_settings_declare_the_call_flags() {
    let text = r#"{"request":{"model":"m","messages":[]},"settings":{"default_max_tokens":7,"use_chat_completions_url_for_anthropic_messages":true,"behavior":{"reasoning_auto_summary":true,"drop_params":true}}}"#;
    let settings = dispatch_input(text).unwrap().settings;
    assert_eq!(settings.default_max_tokens, 7);
    assert!(settings.use_chat_completions_url);
    assert!(settings.behavior.reasoning_auto_summary);
    assert!(settings.behavior.drop_params);
}

#[test]
fn request_forwarded_kwargs_keep_their_order() {
    let text = r#"{"request":{"model":"m","messages":[]},"forwarded":{"mock_response":"hi","model_info":null}}"#;
    let forwarded = dispatch_input(text).unwrap().forwarded;
    let keys: Vec<&str> = forwarded.keys().map(String::as_str).collect();
    assert_eq!(keys, ["mock_response", "model_info"]);
}

#[test]
fn request_session_wire_reads_the_environment_and_key() {
    let wire: SessionWire =
        serde_json::from_str(r#"{"environment":{"A":"B"},"api_key":"sk-test"}"#).unwrap();
    assert_eq!(
        wire.environment.unwrap().get("A").map(String::as_str),
        Some("B")
    );
    assert_eq!(
        wire.api_key
            .as_ref()
            .map(secrecy::ExposeSecret::expose_secret),
        Some("sk-test")
    );
}

#[test]
fn request_mock_answer_carries_the_message_body() {
    let message = mock_message("claude-sonnet-4-5", Some("hi")).unwrap();
    let answer = answer_of(MessagesNativeCallResult::Mock(Box::new(message))).unwrap();
    let MessagesAnswer::Response(Json::Object(fields)) = answer else {
        panic!("a mock answers with its response object");
    };
    assert_eq!(fields.get("type"), Some(&Json::Text("message".to_owned())));
}

#[test]
fn error_none_answer_is_refused() {
    let result = MessagesNativeCallResult::Native(Box::new(MessagesEntryResult::None));
    let failure = answer_of(result).err().unwrap();
    assert_eq!(failure.class, "Exception");
}

#[test]
fn error_status_401_is_the_authentication_class() {
    let redactor = redactor();
    let failure = context(&redactor).status(
        401,
        r#"{"type":"error","error":{"type":"authentication_error"}}"#,
    );
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
    assert_eq!(failure.provider.as_deref(), Some("anthropic"));
}

#[test]
fn error_status_429_is_the_rate_limit_class() {
    let redactor = redactor();
    let failure = context(&redactor).status(429, "rate limited");
    assert_eq!(failure.class, "RateLimitError");
    assert_eq!(failure.status, Some(429));
}

#[test]
fn error_status_529_is_the_internal_server_class() {
    let redactor = redactor();
    let failure = context(&redactor).status(529, "overloaded");
    assert_eq!(failure.class, "InternalServerError");
    // LiteLLM maps Anthropic's 529 onto InternalServerError, whose own status is 500.
    assert_eq!(failure.status, Some(500));
}

#[test]
fn error_payload_names_the_class_under_type() {
    let failure = MessagesFailure {
        class: "AuthenticationError".to_owned(),
        message: "no".to_owned(),
        status: Some(401),
        model: Some("claude-sonnet-4-5".to_owned()),
        provider: Some("anthropic".to_owned()),
    };
    let text = serde_json::to_string(&ErrorPayload::from_failure(&failure)).unwrap();
    assert_eq!(
        text,
        r#"{"type":"AuthenticationError","message":"no","status_code":401,"llm_provider":"anthropic","model":"claude-sonnet-4-5","headers":{}}"#
    );
}

#[test]
fn error_transform_missing_max_tokens_is_a_400() {
    let redactor = redactor();
    let failure = context(&redactor).transform(&TransformError::MissingMaxTokens);
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.status, Some(400));
}

#[test]
fn error_transform_json_is_a_500() {
    let redactor = redactor();
    let encoding = serde_json::from_str::<Json>("{").unwrap_err();
    let failure = context(&redactor).transform(&TransformError::Json(encoding));
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.status, Some(500));
}

#[test]
fn error_missing_credential_is_authentication_401() {
    let redactor = redactor();
    let failure = context(&redactor).prepare(&MessagesPrepareError::MissingCredential);
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
}

#[test]
fn error_resolution_missing_provider_is_a_400() {
    let redactor = redactor();
    let error = ResolutionError::MissingProvider {
        model: "who".to_owned(),
    };
    let failure = context(&redactor).resolution(&error);
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.status, Some(400));
}

#[test]
fn error_native_failure_keeps_its_class_and_status() {
    let redactor = redactor();
    let native = NativeMessagesFailure {
        class: "BadRequestError".to_owned(),
        message: "bad".to_owned(),
        status: Some(400),
        kind: None,
        param: None,
        code: None,
    };
    let failure = context(&redactor).call(&MessagesNativeCallError::Native(Box::new(native)));
    assert_eq!(failure.class, "BadRequestError");
    assert_eq!(failure.message, "bad");
}

#[test]
fn error_raised_exception_keeps_its_class() {
    let redactor = redactor();
    let raised = RaisedException {
        class: "InternalServerError".to_owned(),
        message: "stream broke".to_owned(),
        status: Some(500),
        kind: None,
        param: None,
        code: None,
    };
    let failure = context(&redactor).execute(&MessagesExecuteError::Raised(Box::new(raised)));
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.message, "stream broke");
}

#[test]
fn error_classified_class_keeps_its_message() {
    let redactor = redactor();
    let class = raw_class(401);
    let failure = context(&redactor).execute(&MessagesExecuteError::Classified(Box::new(class)));
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
}

#[test]
fn error_unrepresentable_names_the_field() {
    let redactor = redactor();
    let failure =
        context(&redactor).call(&MessagesNativeCallError::Unrepresentable { field: "top_p" });
    assert_eq!(failure.class, "Exception");
    assert!(failure.message.contains("top_p"));
}

#[test]
fn error_bypassed_call_is_refused() {
    let redactor = redactor();
    let failure = context(&redactor).dispatch(&MessagesDispatchError::Bypassed);
    assert_eq!(failure.class, "Exception");
}

#[test]
fn error_metadata_failure_carries_the_call_context() {
    let redactor = redactor();
    let error = MessagesNativeCallError::Metadata(MetadataError::NotAnObject);
    let failure = context(&redactor).call(&error);
    assert_eq!(failure.class, "Exception");
    assert_eq!(failure.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(failure.provider.as_deref(), Some("anthropic"));
}

#[test]
fn request_forwarded_headers_merge_the_provider_scoped_entries_last() {
    let kwargs: IndexMap<String, Json> = serde_json::from_str(
        r#"{"headers":{"x-a":"caller","x-shared":"caller"},"extra_headers":{"x-b":"extra"},"provider_specific_header":[{"custom_llm_provider":"openai","extra_headers":{"x-o":"openai"}},{"custom_llm_provider":"anthropic, vertex","extra_headers":{"x-shared":"provider","x-org":"1"}}]}"#,
    )
    .unwrap();
    let headers = forwarded_headers(&kwargs, "anthropic").unwrap();
    assert_eq!(headers.get("x-a").map(String::as_str), Some("caller"));
    assert_eq!(headers.get("x-b").map(String::as_str), Some("extra"));
    assert_eq!(headers.get("x-org").map(String::as_str), Some("1"));
    assert_eq!(
        headers.get("x-shared").map(String::as_str),
        Some("provider")
    );
    assert!(!headers.contains_key("x-o"));
}

#[test]
fn error_header_kwargs_must_hold_string_headers() {
    let not_an_object: IndexMap<String, Json> =
        serde_json::from_str(r#"{"headers":["x-a"]}"#).unwrap();
    let message = forwarded_headers(&not_an_object, "anthropic")
        .unwrap_err()
        .to_string();
    assert!(message.starts_with("the headers kwarg must be an object of string headers:"));
    assert!(message.contains("expected a map"));

    let not_a_string: IndexMap<String, Json> =
        serde_json::from_str(r#"{"extra_headers":{"x-org":1}}"#).unwrap();
    let refused = forwarded_headers(&not_a_string, "anthropic")
        .unwrap_err()
        .to_string();
    assert!(refused.starts_with("the extra_headers kwarg must be an object of string headers:"));
    assert!(refused.contains("expected a string"));
}

#[test]
fn request_deadline_defaults_to_six_hundred_seconds() {
    let kwargs: IndexMap<String, Json> = serde_json::from_str("{}").unwrap();
    assert_eq!(deadline(&kwargs, false).unwrap(), Duration::from_secs(600));
}

#[test]
fn request_deadline_prefers_timeout_over_request_timeout() {
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"timeout":"0.5","request_timeout":9}"#).unwrap();
    assert_eq!(
        deadline(&kwargs, false).unwrap(),
        Duration::from_millis(500)
    );
}

#[test]
fn request_deadline_reads_request_timeout_alone() {
    let kwargs: IndexMap<String, Json> = serde_json::from_str(r#"{"request_timeout":9}"#).unwrap();
    assert_eq!(deadline(&kwargs, false).unwrap(), Duration::from_secs(9));
}

#[test]
fn request_deadline_ignores_stream_timeout_off_stream() {
    let kwargs: IndexMap<String, Json> = serde_json::from_str(r#"{"stream_timeout":1}"#).unwrap();
    assert_eq!(deadline(&kwargs, false).unwrap(), Duration::from_secs(600));
}

#[test]
fn request_deadline_uses_stream_timeout_on_stream() {
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"stream_timeout":1,"timeout":2}"#).unwrap();
    assert_eq!(deadline(&kwargs, true).unwrap(), Duration::from_secs(1));
}
