#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::Headers;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use super::HandlerArguments;
use crate::legacy_dispatch::settings::{LegacyInputs, LegacySettings};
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
        provider_affinity_header: None,
        legacy,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: Some(String::from("handler-id")),
    }
}

fn inputs(base_configured: bool, key_configured: bool) -> LegacyInputs {
    let mut settings = LegacySettings::default();
    settings
        .headers
        .insert(String::from("x-global"), String::from("process"));
    LegacyInputs {
        settings: Arc::new(settings),
        base_configured,
        key_configured,
    }
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[rstest]
#[case::call_headers_win(br#"{"model":"m","messages":[],"headers":{"x-call":"own"}}"#.as_slice(), Some(inputs(true, true)), headers(&[("x-call", "own")]))]
#[case::empty_call_headers_take_litellm_headers(br#"{"model":"m","messages":[],"headers":{}}"#.as_slice(), Some(inputs(true, true)), headers(&[("x-global", "process")]))]
#[case::absent_call_headers_take_litellm_headers(br#"{"model":"m","messages":[]}"#.as_slice(), Some(inputs(true, true)), headers(&[("x-global", "process")]))]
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
    Some(inputs(true, true)),
    Some("deployment-key"),
    Some("http://handler.invalid/v1")
)]
#[case::neither_configured(Some(inputs(false, false)), None, None)]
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
        ["temperature"]
    );
}

#[test]
fn seam_handler_embedding_hands_over_input_and_its_params() {
    let body = br#"{"model":"alias","input":["a","b"],"dimensions":8}"#;
    let request = EmbeddingRequest::parse(body).unwrap();
    let arguments = HandlerArguments::embedding(&request, &deployment(None)).unwrap();
    let expected: JsonValue = serde_json::from_str(r#"["a","b"]"#).unwrap();
    assert_eq!(arguments.content, expected);
    assert_eq!(
        arguments.optional_params.keys().collect::<Vec<_>>(),
        ["dimensions"]
    );
    assert!(arguments.headers.is_empty());
}
