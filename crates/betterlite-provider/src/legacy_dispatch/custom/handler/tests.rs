#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Headers;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use super::HandlerArguments;
use crate::legacy_dispatch::settings::{LegacyInputs, LegacySettings};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;

fn deployment(legacy: Option<LegacyInputs>) -> Deployment {
    Deployment {
        model: String::from("my-model"),
        api_base: String::from("http://handler.invalid/v1"),
        endpoint: Url::parse("http://handler.invalid/v1/chat/completions").unwrap(),
        api_key: Some(SecretString::from(String::from("deployment-key"))),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(12),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: Some(String::from("handler-id")),
        aws_environment: None,
    }
}

fn inputs(configured: bool) -> LegacyInputs {
    let mut settings = LegacySettings::default();
    settings
        .headers
        .insert(String::from("x-global"), String::from("process"));
    LegacyInputs {
        settings: Arc::new(settings),
        base_configured: configured,
        key_configured: configured,
    }
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[rstest]
#[case::call_headers_win(br#"{"model":"m","messages":[],"headers":{"x-call":"own"}}"#.as_slice(), Some(inputs(true)), headers(&[("x-call", "own")]))]
#[case::empty_call_headers_take_litellm_headers(br#"{"model":"m","messages":[],"headers":{}}"#.as_slice(), Some(inputs(true)), headers(&[("x-global", "process")]))]
#[case::absent_call_headers_take_litellm_headers(br#"{"model":"m","messages":[]}"#.as_slice(), Some(inputs(true)), headers(&[("x-global", "process")]))]
#[case::no_settings_leave_an_empty_mapping(br#"{"model":"m","messages":[]}"#.as_slice(), None, Headers::new())]
fn seam_handler_headers_fall_back_to_litellm_headers(
    #[case] body: &[u8],
    #[case] legacy: Option<LegacyInputs>,
    #[case] expected: Headers,
) {
    let request = ChatRequest::parse(body).unwrap();
    let arguments = HandlerArguments::chat(&request, &deployment(legacy)).unwrap();
    assert_eq!(arguments.headers, expected);
}

#[rstest]
#[case::both_configured(
    Some(inputs(true)),
    Some("deployment-key"),
    Some("http://handler.invalid/v1")
)]
#[case::neither_configured(Some(inputs(false)), None, None)]
#[case::outside_the_config(None, None, None)]
fn seam_handler_credentials_follow_the_configured_flags(
    #[case] legacy: Option<LegacyInputs>,
    #[case] key: Option<&str>,
    #[case] base: Option<&str>,
) {
    let request = ChatRequest::parse(br#"{"model":"m","messages":[]}"#).unwrap();
    let arguments = HandlerArguments::chat(&request, &deployment(legacy)).unwrap();
    assert_eq!(
        arguments.api_key.as_ref().map(ExposeSecret::expose_secret),
        key
    );
    assert_eq!(arguments.api_base.as_deref(), base);
    assert_eq!(arguments.timeout, Duration::from_secs(12));
    assert_eq!(arguments.model, "my-model");
}

#[test]
fn seam_handler_chat_keeps_messages_apart_from_optional_params() {
    let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"temperature":0.5,"stream":true,"metadata":{"tag":"a"},"headers":{"x-call":"own"}}"#;
    let request = ChatRequest::parse(body).unwrap();
    let arguments = HandlerArguments::chat(&request, &deployment(None)).unwrap();
    let expected: JsonValue = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    assert_eq!(arguments.content, expected);
    assert_eq!(
        arguments.optional_params.keys().collect::<Vec<_>>(),
        ["temperature", "stream"]
    );
    assert_eq!(
        arguments.optional_params.get("stream"),
        Some(&JsonValue::Bool(true))
    );
}

#[rstest]
#[case::extra_fields_pass(br#"{"model":"alias","input":["a","b"],"task_type":"query"}"#.as_slice(), &["task_type"])]
#[case::drop_params_drops_the_openai_params(br#"{"model":"alias","input":["a","b"],"dimensions":8,"user":"u","drop_params":true}"#.as_slice(), &[])]
#[case::additional_drop_params_names_them(br#"{"model":"alias","input":["a","b"],"dimensions":8,"additional_drop_params":["dimensions"]}"#.as_slice(), &[])]
fn seam_handler_embedding_hands_over_input_and_its_params(
    #[case] body: &[u8],
    #[case] expected_params: &[&str],
) {
    let request = EmbeddingRequest::parse(body).unwrap();
    let arguments = HandlerArguments::embedding(&request, &deployment(None)).unwrap();
    let expected: JsonValue = serde_json::from_str(r#"["a","b"]"#).unwrap();
    assert_eq!(arguments.content, expected);
    assert_eq!(
        arguments.optional_params.keys().collect::<Vec<_>>(),
        expected_params
    );
    assert!(arguments.headers.is_empty());
}

#[test]
fn seam_handler_embedding_refuses_the_openai_params() {
    let body = br#"{"model":"alias","input":"a","dimensions":8,"user":"u"}"#;
    let request = EmbeddingRequest::parse(body).unwrap();
    let refused = HandlerArguments::embedding(&request, &deployment(None));
    assert!(matches!(
        refused,
        Err(OperationError::Parameters {
            source: ParameterError::Unsupported { names, .. },
        }) if names == ["dimensions", "user"]
    ));
}
