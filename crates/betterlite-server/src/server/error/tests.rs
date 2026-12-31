#![cfg(test)]

use betterlite_core::operation::chat::provider_refusal;
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, ProviderFailure};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use http::HeaderMap;
use rstest::rstest;

use super::{STREAM_FAILURE_MESSAGE, failure_envelope, reported_status};

const KEY: &str = "sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[rstest]
#[case::number("429", Some(429))]
#[case::decimal_string(r#""400""#, Some(400))]
#[case::lowest_error("400", Some(400))]
#[case::below_errors("399", None)]
#[case::highest_error(r#""599""#, Some(599))]
#[case::above_errors("600", None)]
#[case::vendor_code("1302", None)]
#[case::fraction("429.0", None)]
#[case::symbolic(r#""rate_limit_exceeded""#, None)]
#[case::null("null", None)]
fn reported_status_reads_http_error_codes(#[case] code: &str, #[case] expected: Option<u16>) {
    let parsed: Json = serde_json::from_str(code).unwrap();
    assert_eq!(reported_status(&parsed), expected);
}

fn text(value: &str) -> WireField {
    WireField::Text(value.to_owned())
}

fn failure(
    status: Option<u16>,
    fields: (WireField, WireField),
    mapping: FailureMapping,
) -> ProviderFailure {
    let (error_type, param) = fields;
    let message = String::from("upstream refused sk-private-provider-text");
    ProviderFailure {
        code: None,
        status,
        error_type,
        param,
        message,
        mapping,
    }
}

fn wire(fields: &str) -> String {
    format!(r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}",{fields}}}}}"#)
}

// the origin classifies a raw failure, whose absent and null fields both read as None; a mapped one keeps its own fields; type and param text is redacted; a reader without a redactor writes the generic 500
#[rstest]
#[case::bedrock(
    "bedrock",
    true,
    failure(Some(429), (text("rate_limit_error"), text("model")), FailureMapping::Raw),
    r#""type":"throttling_error","param":null,"code":"429""#
)]
#[case::without_redactor(
    "openai",
    false,
    failure(Some(429), (text("rate_limit_error"), text("model")), FailureMapping::Raw),
    r#""type":null,"param":null,"code":"500""#
)]
#[case::explicit_nulls(
    "openai",
    true,
    failure(Some(400), (WireField::Null, WireField::Null), FailureMapping::Raw),
    r#""type":null,"param":null,"code":"400""#
)]
#[case::mapped_unsupported_params(
    "openai",
    true,
    failure(Some(400), (WireField::MISSING, WireField::Null), FailureMapping::Mapped),
    r#""type":"None","param":null,"code":"400""#
)]
#[case::mapped_credentials(
    "openai",
    true,
    failure(Some(400), (text(KEY), text(KEY)), FailureMapping::Mapped),
    r#""type":"REDACTED","param":"REDACTED","code":"400""#
)]
#[case::raw_without_status(
    "openai",
    true,
    failure(None, (WireField::MISSING, WireField::MISSING), FailureMapping::Raw),
    r#""type":null,"param":null,"code":"500""#
)]
#[case::mapped_without_status(
    "openai",
    true,
    failure(None, (WireField::Null, WireField::Null), FailureMapping::Mapped),
    r#""type":null,"param":null,"code":"500""#
)]
#[case::raw_credentials(
    "openai",
    true,
    failure(Some(400), (text(KEY), text(KEY)), FailureMapping::Raw),
    r#""type":"REDACTED","param":"REDACTED","code":"400""#
)]
fn failure_envelope_classifies_under_the_origin(
    #[case] provider: &str,
    #[case] redacted: bool,
    #[case] reported: ProviderFailure,
    #[case] fields: &str,
) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let fallback = redacted.then_some(&redactor);
    let envelope = failure_envelope(&reported, "chat", provider, fallback).unwrap();
    assert_eq!(envelope, wire(fields));
}

// ProxyException's rules rewrite the code a mapped failure's text names, before the client text replaces it
#[rstest]
#[case::no_healthy_deployment("No healthy deployment available for chat", "429")]
#[case::no_deployments("No deployments available for selected model", "429")]
#[case::tag_routing("Not allowed to access model due to tags configuration", "401")]
#[case::plain("upstream refused", "400")]
fn failure_envelope_applies_the_proxy_codes(#[case] message: &str, #[case] code: &str) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mut reported = failure(
        Some(400),
        (WireField::Null, WireField::Null),
        FailureMapping::Mapped,
    );
    reported.message = message.to_owned();
    let envelope = failure_envelope(&reported, "chat", "openai", Some(&redactor)).unwrap();
    assert_eq!(
        envelope,
        wire(&format!(r#""type":null,"param":null,"code":"{code}""#))
    );
}

#[test]
fn azure_refusal_keeps_the_symbolic_code_and_http_status() {
    let body = br#"{"error":{"code":"content_policy_violation","message":"refused"}}"#;
    let cause = provider_refusal(500, &HeaderMap::new(), body);
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let envelope = failure_envelope(&cause, "chat", "azure", Some(&redactor)).unwrap();
    assert_eq!(
        envelope,
        wire(r#""type":"invalid_request_error","param":null,"code":"500""#)
    );
}
