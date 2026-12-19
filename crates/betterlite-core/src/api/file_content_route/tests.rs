#![cfg(test)]

use betterlite_config::sections::settings::JsonValue;
use http::HeaderMap;
use http::header::{CONTENT_TYPE, HeaderValue};
use indexmap::IndexMap;

use super::{
    ContentLifecycleError, ErrorEnvelope, ProviderHintError, ProviderHints, content_file_id,
    error_param_for, error_type_for, merge_stream_headers, status_error_envelope,
};
use crate::api::model_credentials::CredentialSource;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::error::StatusError;
use std::convert::Infallible;

struct NoSecrets;

impl CredentialSource for NoSecrets {
    type Error = Infallible;

    fn credentials_with_provider(
        &self,
        _model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Infallible> {
        Ok(None)
    }
}

#[test]
fn sources_without_secrets_do_not_invent_credentials() {
    assert!(NoSecrets.provider_secret("model", None).is_none());
}

fn status_error(status: u16, error_type: Option<&str>, param: Option<&str>) -> StatusError {
    StatusError {
        status,
        message: format!("Error code: {status}"),
        error_type: error_type.map(str::to_owned),
        param: param.map(str::to_owned),
        code: None,
    }
}

fn body_value(text: &str) -> JsonValue {
    serde_json::from_str::<JsonValue>(&format!("\"{text}\""))
        .expect("a JSON string is a provider hint")
}

#[rstest::rstest]
#[case::path(
    Some("anthropic"),
    Some("openai"),
    Some("openai"),
    Some("bedrock"),
    "anthropic"
)]
#[case::header(None, Some("azure"), Some("openai"), Some("bedrock"), "azure")]
#[case::query(None, None, Some("vertex_ai"), Some("bedrock"), "vertex_ai")]
#[case::body(None, None, None, Some("bedrock"), "bedrock")]
#[case::default(None, None, None, None, "openai")]
#[case::empty_path(Some(""), Some("azure"), None, None, "azure")]
#[case::empty_header(None, Some(""), Some("vertex_ai"), None, "vertex_ai")]
#[case::empty_query(None, None, Some(""), Some("bedrock"), "bedrock")]
#[case::empty_body(None, None, None, Some(""), "openai")]
fn provider_hints_fall_through_in_order(
    #[case] path: Option<&str>,
    #[case] header: Option<&str>,
    #[case] query: Option<&str>,
    #[case] body: Option<&str>,
    #[case] expected: &str,
) {
    let owned = body.map(body_value);
    let provider = ProviderHints {
        path,
        header,
        query,
        body: owned.as_ref(),
    }
    .provider()
    .expect("the hints name a provider");
    assert_eq!(provider, expected);
}

#[test]
fn a_null_body_falls_through_to_openai() {
    let null_body = serde_json::from_str::<JsonValue>("null").expect("JSON null decodes");
    let provider = ProviderHints {
        path: None,
        header: None,
        query: None,
        body: Some(&null_body),
    }
    .provider()
    .expect("a null hint falls through");
    assert_eq!(provider, "openai");
}

#[test]
fn a_non_text_body_provider_names_the_field() {
    let body = serde_json::from_str::<JsonValue>("1").unwrap();
    let error = ProviderHints {
        path: None,
        header: None,
        query: None,
        body: Some(&body),
    }
    .provider()
    .unwrap_err();
    assert_eq!(error, ProviderHintError::NotText);
    assert_eq!(error.to_string(), "'custom_llm_provider' must be a string");
}

#[test]
fn a_status_error_keeps_the_sdk_fields_and_codes_the_status() {
    let envelope = status_error_envelope(&status_error(
        429,
        Some("rate_limit_error"),
        Some("file_id"),
    ));
    assert_eq!(
        envelope,
        ErrorEnvelope {
            status: 429,
            message: String::from("Error code: 429"),
            error_type: String::from("rate_limit_error"),
            param: Some(String::from("file_id")),
            code: String::from("429"),
        }
    );
}

#[test]
fn a_status_error_with_a_json_body_carries_the_providers_message() {
    let error = StatusError {
        status: 429,
        message: String::from(
            r#"Error code: 429 - {"error":{"message":"slow","type":"rate_limit_error","param":"file_id"}}"#,
        ),
        error_type: Some(String::from("rate_limit_error")),
        param: Some(String::from("file_id")),
        code: None,
    };
    let envelope = status_error_envelope(&error);
    assert_eq!(envelope.message, "slow");
    assert_eq!(envelope.error_type, "rate_limit_error");
    assert_eq!(envelope.param, Some(String::from("file_id")));
    assert_eq!(envelope.code, "429");
}

#[test]
fn a_status_error_without_a_type_falls_back_to_its_status() {
    let envelope = status_error_envelope(&status_error(400, None, Some("None")));
    assert_eq!(envelope.error_type, "invalid_request_error");
    assert_eq!(envelope.param, None);
    assert_eq!(envelope.code, "400");
}

#[rstest::rstest]
#[case::unauthorized(401, None, "authentication_error")]
#[case::forbidden(403, None, "permission_error")]
#[case::rate_limited(429, None, "rate_limit_error")]
#[case::client_error(400, None, "invalid_request_error")]
#[case::server_error(500, None, "internal_server_error")]
#[case::carried(400, Some("invalid_api_key"), "invalid_api_key")]
#[case::literal_none(429, Some("None"), "rate_limit_error")]
fn error_types_use_the_carried_value_or_the_status(
    #[case] status: u16,
    #[case] carried: Option<&str>,
    #[case] expected: &str,
) {
    assert_eq!(error_type_for(carried, status), expected);
}

#[test]
fn a_literal_none_param_is_null() {
    assert_eq!(error_param_for(Some("None")), None);
    assert_eq!(
        error_param_for(Some("file_id")),
        Some(String::from("file_id"))
    );
    assert_eq!(error_param_for(None), None);
}

#[test]
fn lifecycle_failures_carry_litellms_status_type_and_code() {
    let managed = ContentLifecycleError::ManagedHookMissing.envelope();
    assert_eq!(managed.status, 500);
    assert_eq!(managed.message, "Managed files hook not found");
    assert_eq!(managed.error_type, "internal_server_error");
    assert_eq!(managed.param, None);
    assert_eq!(managed.code, "500");

    let raw = ContentLifecycleError::RawStorageUri.envelope();
    assert_eq!(raw.status, 400);
    assert_eq!(raw.error_type, "invalid_request_error");
    assert_eq!(raw.code, "400");
    assert!(
        raw.message
            .starts_with("Raw cloud storage file ids cannot be retrieved directly.")
    );

    let invalid = ContentLifecycleError::InvalidResponse {
        response: String::from("None"),
    }
    .envelope();
    assert_eq!(
        invalid.message,
        "Invalid response - response.response is None - got None"
    );
    assert_eq!(invalid.error_type, "internal_server_error");
}

#[test]
fn stream_headers_keep_the_provider_values_and_fall_back_to_octet_stream() {
    let mut provider = IndexMap::new();
    provider.insert(String::from("content-type"), String::from("text/plain"));
    provider.insert(
        String::from("content-disposition"),
        String::from("attachment"),
    );
    let mut custom = HeaderMap::new();
    custom.insert("x-litellm-version", HeaderValue::from_static("1.105.1"));
    let merged = merge_stream_headers(&provider, &custom);
    assert_eq!(merged.get(CONTENT_TYPE).unwrap(), "text/plain");
    assert_eq!(merged.get("content-disposition").unwrap(), "attachment");
    assert_eq!(merged.get("x-litellm-version").unwrap(), "1.105.1");
}

#[test]
fn stream_headers_let_custom_values_override_the_provider() {
    let mut provider = IndexMap::new();
    provider.insert(String::from("x-litellm-version"), String::from("upstream"));
    let mut custom = HeaderMap::new();
    custom.insert("x-litellm-version", HeaderValue::from_static("proxy"));
    let merged = merge_stream_headers(&provider, &custom);
    assert_eq!(merged.get("x-litellm-version").unwrap(), "proxy");
}

#[test]
fn stream_headers_default_only_when_the_provider_sends_no_content_type() {
    let merged = merge_stream_headers(&IndexMap::new(), &HeaderMap::new());
    assert_eq!(
        merged.get(CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
}

#[rstest::rstest]
#[case::plain("file-abc/content", Some("file-abc"))]
#[case::slashes("a/b/file-abc/content", Some("a/b/file-abc"))]
#[case::suffix_only_content("content", None)]
#[case::other_suffix("file-abc/retrieve", None)]
#[case::empty_id("/content", None)]
fn content_file_ids_strip_the_content_suffix(#[case] rest: &str, #[case] expected: Option<&str>) {
    assert_eq!(content_file_id(rest), expected);
}
