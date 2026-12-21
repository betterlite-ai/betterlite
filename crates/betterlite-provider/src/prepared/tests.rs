#![cfg(test)]

use std::borrow::Cow;
use std::time::Duration;

use betterlite_models::controls::call_params::DropParams;
use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use std::collections::BTreeSet;
use std::error::Error as StdError;

use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, InvalidHeaderName};
use http::{HeaderMap, HeaderName, HeaderValue};

use crate::operation::OperationError;

use super::body;
use super::body::headers as body_headers;
use super::body::headers::HeaderSource;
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
    body_headers::insert_headers(&mut headers, Some(&extra)).unwrap();
    let values: Vec<&str> = headers
        .get_all(CONTENT_TYPE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, vec!["text/plain", "text/csv"]);
}

#[rstest]
#[case::authorization("authorization")]
#[case::proxy("Proxy-Authorization")]
#[case::key("x-api-key")]
#[case::api_key("Api-Key")]
#[case::google("x-goog-api-key")]
#[case::apim("ocp-apim-subscription-key")]
#[case::apim_mixed("Ocp-Apim-Subscription-Key")]
#[case::cookie("Cookie")]
#[case::session("Set-Cookie")]
#[case::auth("x-auth-token")]
#[case::access("x-access-token")]
#[case::identity("x-id-token")]
#[case::refresh("x-refresh-token")]
#[case::aws("x-amz-security-token")]
#[case::databricks("x-databricks-token")]
#[case::mcp("x-mcp-auth")]
#[case::custom_key("custom-api-key")]
#[case::custom_token("custom-access-token")]
fn every_credential_header_is_sensitive_and_kept_on_the_wire(#[case] name: &str) {
    let extra = supplied(&[(name, "credential-sentinel"), ("x-trace", "visible")]);
    let mut headers = HeaderMap::new();
    body_headers::insert_headers(&mut headers, Some(&extra)).unwrap();
    let value = headers.get(name).unwrap();
    assert!(value.is_sensitive(), "{name} is sensitive");
    assert_eq!(value.to_str().unwrap(), "credential-sentinel");
    assert!(!headers.get("x-trace").unwrap().is_sensitive());
    let printed = format!("{headers:?}");
    assert!(!printed.contains("credential-sentinel"), "{printed}");
    assert!(printed.contains("visible"), "{printed}");
}

#[test]
fn mark_sensitive_redacts_existing_credential_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer existing"));
    headers.insert("x-api-key", HeaderValue::from_static("existing-key"));
    let mut visible = HeaderValue::from_static("visible");
    visible.set_sensitive(true);
    headers.insert("x-other", visible);
    body_headers::mark_sensitive(&mut headers);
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
    let error = body_headers::insert_headers(&mut headers, Some(&extra)).unwrap_err();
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
    let error = body_headers::insert_headers(&mut headers, Some(&extra)).unwrap_err();
    assert!(matches!(error, OperationError::Parameters { .. }));
    assert!(error.to_string().contains("max size reached"));
}

fn validated_text(entries: &IndexMap<String, String>) -> Vec<(String, String)> {
    body_headers::sources::validated_sources(
        None,
        body_headers::merged_sources(Headers::new(), entries),
    )
    .into_iter()
    .map(|(name, source)| match source {
        HeaderSource::Text(value) => (name, value.into_owned()),
        HeaderSource::Secret(_) => panic!("unexpected secret for {name}"),
    })
    .collect()
}

#[test]
fn validated_entries_add_the_default_content_type_only_when_absent() {
    let plain = IndexMap::from([(String::from("x-trace"), String::from("visible"))]);
    let mut expected = plain.clone();
    expected.insert(
        String::from("Content-Type"),
        String::from("application/json"),
    );
    assert_eq!(
        validated_text(&plain),
        expected.into_iter().collect::<Vec<_>>()
    );
    let lowercase = IndexMap::from([(String::from("content-type"), String::from("text/plain"))]);
    assert_eq!(
        validated_text(&lowercase),
        lowercase.into_iter().collect::<Vec<_>>()
    );
    let canonical = IndexMap::from([(String::from("Content-Type"), String::from("text/csv"))]);
    assert_eq!(
        validated_text(&canonical),
        canonical.into_iter().collect::<Vec<_>>()
    );
    let other_case = IndexMap::from([(String::from("CONTENT-TYPE"), String::from("text/plain"))]);
    let mut expected_other = other_case.clone();
    expected_other.insert(
        String::from("Content-Type"),
        String::from("application/json"),
    );
    assert_eq!(
        validated_text(&other_case),
        expected_other.into_iter().collect::<Vec<_>>()
    );
}

fn content_type_values(headers: &HeaderMap) -> Vec<&str> {
    headers
        .get_all(CONTENT_TYPE)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect()
}

#[rstest]
#[case::buffered(false, "application/json")]
#[case::stream(true, "text/event-stream")]
fn sdk_defaults_accept_json_on_a_buffered_call(#[case] stream: bool, #[case] expected: &str) {
    let defaults = body_headers::sdk_headers_from_entries(None, &IndexMap::new(), stream).unwrap();
    assert_eq!(defaults.get(ACCEPT).unwrap(), expected);
    let entries = IndexMap::from([(String::from("Accept"), String::from("text/plain"))]);
    let replaced = body_headers::sdk_headers_from_entries(None, &entries, stream).unwrap();
    let values: Vec<_> = replaced
        .get_all(ACCEPT)
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(values, ["text/plain"]);
}

#[test]
fn sdk_defaults_keep_content_type_before_lowercase_caller_spellings() {
    let key = SecretString::from(String::from("deployment-key"));
    let lowercase = IndexMap::from([(String::from("content-type"), String::from("text/plain"))]);
    let sdk_lower = body_headers::sdk_headers_from_entries(Some(&key), &lowercase, false).unwrap();
    assert_eq!(
        content_type_values(&sdk_lower),
        ["application/json", "text/plain"]
    );
    assert!(sdk_lower.get(AUTHORIZATION).unwrap().is_sensitive());
    assert!(!format!("{sdk_lower:?}").contains("deployment-key"));
    let canonical = IndexMap::from([(String::from("Content-Type"), String::from("text/plain"))]);
    let sdk_canonical =
        body_headers::sdk_headers_from_entries(Some(&key), &canonical, false).unwrap();
    assert_eq!(content_type_values(&sdk_canonical), ["text/plain"]);
    let base_lower = body_headers::validated_wire_headers(&key, &lowercase).unwrap();
    assert_eq!(content_type_values(&base_lower), ["text/plain"]);
    let base_canonical = body_headers::validated_wire_headers(&key, &canonical).unwrap();
    assert_eq!(content_type_values(&base_canonical), ["text/plain"]);
}

#[test]
fn generated_sources_keep_credentials_secret_and_borrow_callers() {
    let generated = body_headers::sources::generated_sources(supplied(&[
        ("Authorization", "Bearer copilot-key"),
        ("X-MCP-Auth", "mcp-key"),
        ("x-shared", "value"),
    ]));
    assert!(
        matches!(
            generated.get("Authorization"),
            Some(HeaderSource::Secret(_))
        ),
        "Authorization stays a secret"
    );
    assert!(
        matches!(generated.get("X-MCP-Auth"), Some(HeaderSource::Secret(_))),
        "X-MCP-Auth stays a secret"
    );
    let Some(HeaderSource::Text(plain)) = generated.get("x-shared") else {
        panic!("the plain header stays readable text");
    };
    assert!(matches!(plain, Cow::Owned(_)));
    let entries = IndexMap::from([(String::from("x-shared"), String::from("caller"))]);
    let borrowed = body_headers::merged_sources(Headers::new(), &entries);
    let Some(HeaderSource::Text(value)) = borrowed.get("x-shared") else {
        panic!("the caller header stays readable text");
    };
    assert!(matches!(value, Cow::Borrowed(_)));
    assert_eq!(value.as_ref(), "caller");
}

#[test]
fn merge_header_entries_overlays_matching_names_in_place() {
    let entries = IndexMap::from([
        (String::from("x-shared"), String::from("body")),
        (String::from("x-body"), String::from("one")),
    ]);
    let overlay = supplied(&[("X-New", "two"), ("x-shared", "extra")]);
    let merged = body_headers::merge_header_entries(&entries, &overlay);
    assert_eq!(
        merged.into_iter().collect::<Vec<_>>(),
        vec![
            (String::from("x-shared"), String::from("extra")),
            (String::from("x-body"), String::from("one")),
            (String::from("X-New"), String::from("two")),
        ]
    );
}
