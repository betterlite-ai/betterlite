#![cfg(test)]

use std::time::Duration;

use betterlite_models::controls::call_params::DropParams;
use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use std::collections::BTreeSet;
use std::error::Error as StdError;

use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use http::header::{AUTHORIZATION, CONTENT_TYPE, InvalidHeaderName, PROXY_AUTHORIZATION};
use http::{HeaderMap, HeaderName, HeaderValue};

use crate::operation::OperationError;

use super::body;
use super::deployment::{Deployment, DeploymentError};

fn text(value: &str) -> JsonValue {
    JsonValue::Text(value.to_owned())
}

fn number(value: i64) -> JsonValue {
    JsonValue::Number(Number::from(value))
}

fn params(pairs: &[(&str, JsonValue)]) -> IndexMap<String, JsonValue> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn parses_string_retries(result: &Result<Deployment, DeploymentError>) {
    assert_eq!(result.as_ref().expect("valid").max_retries, Some(3));
}

fn parses_number_retries(result: &Result<Deployment, DeploymentError>) {
    assert_eq!(result.as_ref().expect("valid").max_retries, Some(5));
}

fn rejects_bad_retries(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(result, Err(DeploymentError::MaxRetries { .. })));
}

fn rejects_bad_retries_type(result: &Result<Deployment, DeploymentError>) {
    let Err(DeploymentError::FieldType { field, expected }) = result else {
        panic!("a boolean max_retries is a field type error");
    };
    assert_eq!((*field, *expected), ("max_retries", "an integer"));
}

fn keeps_flag_drop_params(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(
        result.as_ref().expect("valid").drop_params,
        Some(DropParams::Flag(true))
    ));
}

fn parses_text_drop_params(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(
        &result.as_ref().expect("valid").drop_params,
        Some(DropParams::Text(given)) if given == "yes-please"
    ));
}

fn unsets_bad_drop_params(result: &Result<Deployment, DeploymentError>) {
    assert!(result.as_ref().expect("valid").drop_params.is_none());
}

fn keeps_affinity_header(result: &Result<Deployment, DeploymentError>) {
    assert_eq!(
        result
            .as_ref()
            .expect("valid")
            .provider_affinity_header
            .as_deref(),
        Some("x-session-id")
    );
}

fn accepts_params(result: &Result<Deployment, DeploymentError>) {
    assert_eq!(result.as_ref().expect("valid").model, "m");
}

fn rejects_forbidden_affinity(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(
        result,
        Err(DeploymentError::ProviderAffinityHeader { .. })
    ));
}

fn rejects_missing_model(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(result, Err(DeploymentError::MissingModel)));
}

fn rejects_bad_api_base(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(result, Err(DeploymentError::ApiBase { .. })));
}

fn rejects_bad_timeout(result: &Result<Deployment, DeploymentError>) {
    if let Err(DeploymentError::FieldType { field, .. }) = result {
        assert_eq!(*field, "timeout");
    } else {
        panic!("a string timeout is a field type error");
    }
}

fn defaults_to_the_openai_base_and_long_timeout(result: &Result<Deployment, DeploymentError>) {
    let deployment = result.as_ref().expect("valid");
    assert_eq!(deployment.api_base, "https://api.openai.com/v1");
    assert_eq!(
        deployment.endpoint.as_str(),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(deployment.timeout, Duration::from_mins(100));
    assert!(deployment.api_key.is_none());
    assert!(deployment.organization.is_none());
    assert!(deployment.max_retries.is_none());
    assert!(deployment.drop_params.is_none());
    assert!(deployment.additional_drop_params.is_empty());
}

fn reads_the_given_connection_values(result: &Result<Deployment, DeploymentError>) {
    let deployment = result.as_ref().expect("valid");
    assert_eq!(
        deployment.endpoint.as_str(),
        "http://h:1/base/chat/completions"
    );
    assert_eq!(deployment.api_key.as_ref().unwrap().expose_secret(), "k");
    assert_eq!(deployment.organization.as_deref(), Some("o"));
    assert_eq!(deployment.timeout, Duration::from_secs(12));
}

fn rejects_negative_timeout(result: &Result<Deployment, DeploymentError>) {
    assert!(matches!(result, Err(DeploymentError::Timeout { .. })));
}

#[rstest]
#[case::string_max_retries(params(&[("model", text("m")), ("max_retries", text("3"))]), parses_string_retries)]
#[case::number_max_retries(params(&[("model", text("m")), ("max_retries", number(5))]), parses_number_retries)]
#[case::text_max_retries(params(&[("model", text("m")), ("max_retries", text("three"))]), rejects_bad_retries)]
#[case::bool_max_retries(params(&[("model", text("m")), ("max_retries", JsonValue::Bool(true))]), rejects_bad_retries_type)]
#[case::flag_drop_params(params(&[("model", text("m")), ("drop_params", JsonValue::Bool(true))]), keeps_flag_drop_params)]
#[case::text_drop_params(params(&[("model", text("m")), ("drop_params", text("yes-please"))]), parses_text_drop_params)]
#[case::number_drop_params(params(&[("model", text("m")), ("drop_params", number(5))]), unsets_bad_drop_params)]
#[case::affinity_header(params(&[("model", text("m")), ("provider_affinity_header", text("x-session-id"))]), keeps_affinity_header)]
#[case::forbidden_affinity(params(&[("model", text("m")), ("provider_affinity_header", text("authorization"))]), rejects_forbidden_affinity)]
#[case::reserved_keys(params(&[("self", text("x")), ("params", text("y")), ("__class__", text("z")), ("model", text("m"))]), accepts_params)]
#[case::default_connection(params(&[("model", text("m"))]), defaults_to_the_openai_base_and_long_timeout)]
#[case::given_connection(params(&[("model", text("m")), ("api_base", text("http://h:1/base/")), ("api_key", text("k")), ("organization", text("o")), ("timeout", number(12))]), reads_the_given_connection_values)]
#[case::missing_model(params(&[]), rejects_missing_model)]
#[case::bad_api_base(params(&[("model", text("m")), ("api_base", text("not a url"))]), rejects_bad_api_base)]
#[case::bad_timeout(params(&[("model", text("m")), ("timeout", text("60"))]), rejects_bad_timeout)]
#[case::negative_timeout(params(&[("model", text("m")), ("timeout", number(-1))]), rejects_negative_timeout)]
#[case::string_flag_drop_params(params(&[("model", text("m")), ("drop_params", text("true"))]), keeps_flag_drop_params)]
fn provider_framework_tests_behavior(
    #[case] given: IndexMap<String, JsonValue>,
    #[case] check: fn(&Result<Deployment, DeploymentError>),
) {
    check(&Deployment::from_params(given));
}

mod drop_policy;
mod identity;

#[test]
fn owned_headers_key_stays_out_of_the_fields() {
    let deployment =
        Deployment::from_params(params(&[("model", text("gpt-4"))])).expect("the deployment");
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let request = ChatRequest::parse(
        br#"{"model":"gpt-4","messages":[],"temperature":0.5,"headers":{"x-body":"one"},"extra_headers":{"x-extra":"two"}}"#,
    )
    .expect("the chat request");
    let fields = body::chat_request_fields(&request).expect("the request fields");
    assert!(
        fields.params.contains_key("headers"),
        "azure still reads the headers map from chat_request_fields"
    );
    let mapping = body::listed_parameters(&fields.params, &["temperature"], "gpt-4", &deployment)
        .expect("the parameters map");
    assert!(!mapping.standard.contains_key("headers"));
    assert!(!mapping.provider_fields.contains_key("headers"));
    let body = body::chat_fields(&request, "gpt-4", &catalog, &deployment).expect("the chat body");
    assert_eq!(
        body.get("temperature"),
        Some(&JsonValue::Number(Number::from_f64(0.5).expect("a number")))
    );
    assert!(
        body.get("headers").is_none(),
        "headers stays out of the body"
    );
    assert!(body.get("extra_headers").is_none());
}

fn supplied(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn differently_cased_supplied_names_become_separate_values() {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("default"));
    let extra = supplied(&[("Content-Type", "text/plain"), ("content-type", "text/csv")]);
    body::headers::insert_headers(&mut headers, Some(&extra)).unwrap();
    let values: Vec<&str> = headers
        .get_all(CONTENT_TYPE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, vec!["text/plain", "text/csv"]);
}

#[test]
fn every_credential_header_is_sensitive_and_kept_on_the_wire() {
    let extra = supplied(&[
        ("authorization", "Bearer auth-sentinel"),
        ("Proxy-Authorization", "Basic proxy-sentinel"),
        ("x-api-key", "x-key-sentinel"),
        ("Api-Key", "api-key-sentinel"),
        ("x-goog-api-key", "google-key-sentinel"),
        ("Cookie", "cookie-sentinel"),
    ]);
    let mut headers = HeaderMap::new();
    body::headers::insert_headers(&mut headers, Some(&extra)).unwrap();
    assert_sensitive(&headers, &AUTHORIZATION, "Bearer auth-sentinel");
    assert_sensitive(&headers, &PROXY_AUTHORIZATION, "Basic proxy-sentinel");
    assert_sensitive(
        &headers,
        &HeaderName::from_static("x-api-key"),
        "x-key-sentinel",
    );
    assert_sensitive(
        &headers,
        &HeaderName::from_static("api-key"),
        "api-key-sentinel",
    );
    assert_sensitive(
        &headers,
        &HeaderName::from_static("x-goog-api-key"),
        "google-key-sentinel",
    );
    assert_sensitive(
        &headers,
        &HeaderName::from_static("cookie"),
        "cookie-sentinel",
    );
    let printed = format!("{headers:?}");
    assert!(!printed.contains("auth-sentinel"), "{printed}");
    assert!(!printed.contains("proxy-sentinel"), "{printed}");
    assert!(!printed.contains("x-key-sentinel"), "{printed}");
    assert!(!printed.contains("api-key-sentinel"), "{printed}");
    assert!(!printed.contains("google-key-sentinel"), "{printed}");
    assert!(!printed.contains("cookie-sentinel"), "{printed}");
}

fn assert_sensitive(headers: &HeaderMap, name: &HeaderName, expected: &str) {
    let value = headers.get(name).unwrap();
    assert!(value.is_sensitive(), "{name} is sensitive");
    assert_eq!(value.to_str().unwrap(), expected);
}

#[test]
fn mark_sensitive_redacts_existing_credential_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer existing"));
    headers.insert("x-api-key", HeaderValue::from_static("existing-key"));
    let mut visible = HeaderValue::from_static("visible");
    visible.set_sensitive(true);
    headers.insert("x-other", visible);
    body::headers::mark_sensitive(&mut headers);
    assert!(headers.get(AUTHORIZATION).unwrap().is_sensitive());
    assert!(headers.get("x-api-key").unwrap().is_sensitive());
    assert!(headers.get("x-other").unwrap().is_sensitive());
    let printed = format!("{headers:?}");
    assert!(!printed.contains("existing"), "{printed}");
    assert!(!printed.contains("visible"), "{printed}");
}

#[test]
fn an_invalid_header_name_keeps_its_typed_source() {
    let extra = supplied(&[("bad name", "value")]);
    let mut headers = HeaderMap::new();
    let error = body::headers::insert_headers(&mut headers, Some(&extra)).unwrap_err();
    assert!(matches!(error, OperationError::Encode { .. }));
    assert!(error.to_string().contains("bad name"));
    let mut typed = false;
    let mut source: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(cause) = source {
        if cause.downcast_ref::<InvalidHeaderName>().is_some() {
            typed = true;
            break;
        }
        source = cause.source();
    }
    assert!(typed, "the source chain keeps InvalidHeaderName: {error:?}");
}

fn filled_header_map() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for index in 0_u32..40_000 {
        let name = format!("x-fill-{index}");
        let field = HeaderName::from_bytes(name.as_bytes()).unwrap();
        if headers
            .try_append(field, HeaderValue::from_static("v"))
            .is_err()
        {
            break;
        }
    }
    headers
}

#[test]
fn a_full_header_map_answers_a_parameter_error() {
    let mut headers = filled_header_map();
    let extra = supplied(&[("x-over", "v")]);
    let error = body::headers::insert_headers(&mut headers, Some(&extra)).unwrap_err();
    assert!(matches!(error, OperationError::Parameters { .. }));
    assert!(error.to_string().contains("max size reached"));
}
