#![cfg(test)]

use std::time::Duration;

use betterlite_models::controls::call_params::DropParams;
use betterlite_models::params::ParameterError;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use rstest::rstest;
use url::Url;

use super::checked_request;
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;

const OLDER: &str = "text-embedding-ada-002";
const NEWER: &str = "text-embedding-3-small";

fn deployment(model: &str) -> Deployment {
    Deployment {
        model: model.to_owned(),
        api_base: String::from("http://127.0.0.1:9/v1"),
        endpoint: Url::parse("http://127.0.0.1:9/v1/chat/completions").unwrap(),
        api_key: None,
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        aws_environment: None,
    }
}

fn request(body: &str) -> EmbeddingRequest {
    serde_json::from_str(body).unwrap()
}

#[test]
fn an_older_openai_model_refuses_dimensions_before_sending() {
    let given = request(r#"{"input":"a","dimensions":8}"#);
    let refused = checked_request(&given, "openai", &deployment(OLDER)).unwrap_err();
    let OperationError::Parameters {
        source: ParameterError::Unsupported { model, names },
    } = refused
    else {
        panic!("dimensions is refused as an unsupported parameter");
    };
    assert_eq!(model, OLDER);
    assert_eq!(names, [String::from("dimensions")]);
}

#[rstest]
#[case::call_flag(r#"{"input":"a","dimensions":8,"drop_params":true}"#, false, None)]
#[case::global_flag(r#"{"input":"a","dimensions":8}"#, true, None)]
#[case::deployment_flag(r#"{"input":"a","dimensions":8}"#, false, Some(true))]
fn a_drop_flag_drops_dimensions_on_an_older_model(
    #[case] body: &str,
    #[case] global: bool,
    #[case] deployed: Option<bool>,
) {
    let mut entry = deployment(OLDER);
    entry.global_drop_params = global;
    entry.drop_params = deployed.map(DropParams::Flag);
    let sent = checked_request(&request(body), "openai", &entry).unwrap();
    assert_eq!(sent.dimensions, None);
    assert!(!sent.passthrough.contains_key("drop_params"));
}

#[test]
fn a_false_call_flag_still_refuses_dimensions() {
    let given = request(r#"{"input":"a","dimensions":8,"drop_params":false}"#);
    checked_request(&given, "openai", &deployment(OLDER)).unwrap_err();
}

#[test]
fn allowed_openai_params_keeps_dimensions_on_an_older_model() {
    let given = request(r#"{"input":"a","dimensions":8,"allowed_openai_params":["dimensions"]}"#);
    let sent = checked_request(&given, "openai", &deployment(OLDER)).unwrap();
    assert_eq!(sent.dimensions, Some(8));
    assert!(!sent.passthrough.contains_key("allowed_openai_params"));
}

#[rstest]
#[case::newer_openai_model("openai", NEWER)]
#[case::azure_any_model("azure", OLDER)]
fn dimensions_stay_where_the_provider_supports_them(#[case] provider: &str, #[case] model: &str) {
    let given = request(r#"{"input":"a","dimensions":8}"#);
    let sent = checked_request(&given, provider, &deployment(model)).unwrap();
    assert_eq!(sent.dimensions, Some(8));
}

#[test]
fn additional_drop_params_removes_user_and_keeps_dimensions() {
    let given =
        request(r#"{"input":"a","dimensions":8,"user":"u1","additional_drop_params":["user"]}"#);
    let sent = checked_request(&given, "openai", &deployment(NEWER)).unwrap();
    assert_eq!(sent.user, None);
    assert_eq!(sent.dimensions, Some(8));
    assert!(!sent.passthrough.contains_key("additional_drop_params"));
}

#[test]
fn the_deployment_additional_drop_params_apply_without_a_call_list() {
    let mut entry = deployment(NEWER);
    entry.additional_drop_params = vec![String::from("user")];
    let given = request(r#"{"input":"a","user":"u1"}"#);
    let sent = checked_request(&given, "openai", &entry).unwrap();
    assert_eq!(sent.user, None);
}

#[rstest]
#[case::openai_reads_the_named_format("openai", Some(EncodingFormat::Base64))]
#[case::azure_drops_it("azure", None)]
fn a_dropped_encoding_format_survives_only_on_openai(
    #[case] provider: &str,
    #[case] expected: Option<EncodingFormat>,
) {
    let given = request(
        r#"{"input":"a","encoding_format":"base64","additional_drop_params":["encoding_format"]}"#,
    );
    let sent = checked_request(&given, provider, &deployment(NEWER)).unwrap();
    assert_eq!(sent.encoding_format, expected);
}

#[test]
fn provider_kwargs_and_litellm_keys_stay_while_null_kwargs_leave() {
    let given = request(
        r#"{"input":"a","custom":1,"empty":null,"headers":{"x-a":"1"},"mock_response":[0.5]}"#,
    );
    let sent = checked_request(&given, "openai", &deployment(NEWER)).unwrap();
    assert!(sent.passthrough.contains_key("custom"));
    assert!(sent.passthrough.contains_key("headers"));
    assert!(sent.passthrough.contains_key("mock_response"));
    assert!(!sent.passthrough.contains_key("empty"));
    assert_eq!(sent.input, given.input);
}
