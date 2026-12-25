#![cfg(test)]

use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::initialize_prompt_security;
use crate::generic_guardrail_contracts::StreamingTransformMode;

#[test]
fn copies_supplied_fields() {
    let params = decode_litellm_params(
        br#"{
        "guardrail":"prompt_security","mode":["pre_call","post_call"],
        "api_base":"https://protect.example","api_key":"test-key","timeout":0.25,
        "default_on":false,"streaming_transform_mode":"incremental_diff",
        "file_sanitization_fail_open":false,"block_on_file_modify":true
    }"#,
    )
    .unwrap();
    let args = initialize_prompt_security(&params, Some("policy")).unwrap();
    assert_eq!(args.guardrail_name, "policy");
    assert_eq!(args.event_hook, params.mode);
    assert_eq!(args.default_on, Some(false));
    assert_eq!(args.api_base.as_deref(), Some("https://protect.example"));
    assert_eq!(args.api_key.unwrap().expose_secret(), "test-key");
    assert_eq!(args.timeout, Some(0.25_f64));
    assert_eq!(
        args.streaming_transform_mode,
        Some(StreamingTransformMode::IncrementalDiff)
    );
    assert_eq!(args.file_sanitization_fail_open, Some(false));
    assert_eq!(args.block_on_file_modify, Some(true));
}

#[rstest]
#[case::absent("")]
#[case::null(r#","default_on":null,"streaming_transform_mode":null,"file_sanitization_fail_open":null,"block_on_file_modify":null,"timeout":null"#)]
fn optional_settings(#[case] extra: &str) {
    let json = format!(r#"{{"guardrail":"prompt_security","mode":"pre_call"{extra}}}"#);
    let params = decode_litellm_params(json.as_bytes()).unwrap();
    let args = initialize_prompt_security(&params, None).unwrap();
    assert_eq!(args.guardrail_name, "");
    assert_eq!(args.event_hook, params.mode);
    assert!(args.api_key.is_none());
    assert_eq!(args.api_base, None);
    assert_eq!(args.default_on, None);
    assert_eq!(args.timeout, None);
    assert_eq!(args.streaming_transform_mode, None);
    assert_eq!(args.file_sanitization_fail_open, None);
    assert_eq!(args.block_on_file_modify, None);
}

#[rstest]
#[case::mode("streaming_transform_mode")]
#[case::fail_open("file_sanitization_fail_open")]
#[case::on_modify("block_on_file_modify")]
fn invalid_field(#[case] field: &str) {
    let json = format!(r#"{{"guardrail":"prompt_security","mode":"pre_call","{field}":"bad"}}"#);
    let params = decode_litellm_params(json.as_bytes()).unwrap();
    let error = initialize_prompt_security(&params, None).unwrap_err();
    assert!(error.to_string().contains(field));
}
