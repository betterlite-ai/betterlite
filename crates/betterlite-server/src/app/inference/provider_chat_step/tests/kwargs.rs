use std::collections::BTreeMap;

use rstest::rstest;

use crate::app::inference::provider_chat_step::kwargs::provider_kwargs;

#[rstest]
#[case::routed(r#"{"litellm_metadata":{"model_group":"chat","trace_id":"child"},"num_retries":4,"drop_params":"true"}"#, "child", "0")]
#[case::empty_metadata(
    r#"{"metadata":{},"litellm_metadata":{"session_id":"fallback"},"max_retries":3,"drop_params":true}"#,
    "fallback",
    "3"
)]
#[case::null_metadata(
    r#"{"metadata":null,"litellm_metadata":{"trace_id":"fallback"},"num_retries":2,"drop_params":true}"#,
    "fallback",
    "2"
)]
#[case::routed_secondary(
    r#"{"metadata":{"trace_id":"primary"},"litellm_metadata":{"model_group":"chat","session_id":"secondary"},"num_retries":3,"drop_params":true}"#,
    "primary",
    "0"
)]
#[case::direct(
    r#"{"metadata":{"session_id":"root"},"num_retries":2,"drop_params":true}"#,
    "root",
    "2"
)]
#[case::separate(r#"{"metadata":{"model_group":"chat","session_id":"root"},"litellm_metadata":{"trace_id":"child"},"drop_params":true}"#, "root", "0")]
fn openai_provider_kwargs_resolve_session_ids_and_retry_policy(
    #[case] input: &str,
    #[case] expected_id: &str,
    #[case] retries: &str,
) {
    let request = serde_json::from_str(input).unwrap();
    let kwargs = provider_kwargs(&request, "gpt-4o-mini", None, None, &BTreeMap::new()).unwrap();
    assert_eq!(kwargs["acompletion"].get(), "true");
    assert_eq!(kwargs["custom_llm_provider"].get(), r#""openai""#);
    assert_eq!(kwargs["drop_params"].get(), "true");
    assert_eq!(kwargs["max_retries"].get(), retries);
    assert!(!kwargs.contains_key("num_retries"));
    let expected = serde_json::to_string(expected_id).unwrap();
    assert_eq!(kwargs["litellm_session_id"].get(), expected);
    assert_eq!(kwargs["litellm_trace_id"].get(), expected);
    assert!(kwargs["metadata"].get().contains(expected_id));
}

#[test]
fn openai_provider_kwargs_resolve_explicit_overrides_before_defaults() {
    let request = serde_json::from_str(
        r#"{
        "force_timeout":0,"verbose":true,"request_timeout":12,
        "base_url":"https://us.api.openai.com/v1","api_base":"https://example.test",
        "model_info":{"base_model":"gpt-5"},"metadata":{"model_info":{"base_model":"ignored"}},
        "bos_token":"begin","aws_region_name":"us-west-2","max_agentic_loops":5
    }"#,
    )
    .unwrap();
    let kwargs =
        provider_kwargs(&request, "fine-tune", None, Some(30.0), &BTreeMap::new()).unwrap();
    assert_eq!(kwargs["force_timeout"].get(), "0");
    assert_eq!(kwargs["verbose"].get(), "true");
    assert_eq!(kwargs["timeout"].get(), "12");
    assert_eq!(kwargs["data_residency"].get(), r#""us""#);
    assert_eq!(kwargs["base_model"].get(), r#""gpt-5""#);
    assert_eq!(
        kwargs["custom_prompt_dict"].get(),
        r#"{"fine-tune":{"bos_token":"begin"}}"#
    );
    assert_eq!(kwargs["aws_region_name"].get(), r#""us-west-2""#);
    assert!(!kwargs.contains_key("max_agentic_loops"));
}

#[test]
fn openai_provider_kwargs_resolve_nulls_and_metadata_fallbacks() {
    let request = serde_json::from_str(
        r#"{
        "force_timeout":null,"verbose":null,"metadata":{"model_info":{"base_model":"parent"}}
    }"#,
    )
    .unwrap();
    let kwargs = provider_kwargs(
        &request,
        "local",
        Some("https://example.test"),
        Some(30.0),
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(kwargs["force_timeout"].get(), "600");
    assert_eq!(kwargs["verbose"].get(), "false");
    assert_eq!(kwargs["timeout"].get(), "30.0");
    assert_eq!(kwargs["base_model"].get(), r#""parent""#);
    assert_eq!(kwargs["data_residency"].get(), "null");
    assert!(!kwargs.contains_key("aws_region_name"));
}
