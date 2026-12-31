#![cfg(test)]

use betterlite_http::error::ProviderFailure;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;

use super::{STREAM_FAILURE_MESSAGE, failure_envelope, reported_status};
use crate::routes::completions::streaming::chunks::{Origin, ProviderOrigin};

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

// the origin's provider classifies the failure, and a reader without a redactor writes the generic 500
#[rstest]
#[case::bedrock(
    Origin::Bedrock,
    true,
    r#""type":"throttling_error","param":null,"code":"429""#
)]
#[case::without_redactor(
    Origin::Provider(ProviderOrigin::new("openai")),
    false,
    r#""type":null,"param":null,"code":"500""#
)]
fn failure_envelope_classifies_under_the_origin(
    #[case] origin: Origin,
    #[case] redacted: bool,
    #[case] fields: &str,
) {
    let failure = ProviderFailure {
        status: 429,
        error_type: Some(String::from("rate_limit_error")),
        param: Some(String::from("model")),
        message: String::from("upstream refused sk-private-provider-text"),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let fallback = redacted.then_some(&redactor);
    let envelope = failure_envelope(&failure, "chat", &origin, fallback).unwrap();
    let expected = format!(r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}",{fields}}}}}"#);
    assert_eq!(envelope, expected);
}
