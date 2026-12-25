use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::support::{object, value};
use crate::app::pass_through::llm_pipeline::pipeline::call_args::passthrough_args;

#[rstest]
#[case::gigachat_without_a_client("gigachat", None, Some((600, 5)))]
#[case::gigachat_with_its_own_client("gigachat", Some(value(r#"{"timeout": 30}"#)), None)]
#[case::another_provider("vllm", None, None)]
fn pipeline_gigachat_gets_the_pooled_client(
    #[case] provider: &str,
    #[case] client: Option<JsonValue>,
    #[case] expected: Option<(u64, u64)>,
) {
    let mut data =
        object(r#"{"method": "POST", "endpoint": "api/v1/chat/completions", "model": "GigaChat"}"#);
    let provider_value = JsonValue::String(provider.to_owned());
    data.insert("custom_llm_provider".to_owned(), provider_value);
    if let Some(given) = client {
        data.insert("client".to_owned(), given);
    }
    let args = passthrough_args(&data, None).unwrap();
    let timeouts = args
        .client
        .map(|pooled| (pooled.timeout.as_secs(), pooled.connect_timeout.as_secs()));
    assert_eq!(timeouts, expected);
}

#[rstest]
#[case::data_without_a_model(r#"{"method": "POST", "endpoint": "invoke"}"#, "anthropic.claude")]
#[case::data_with_its_own_model(
    r#"{"method": "POST", "endpoint": "invoke", "model": "data-model"}"#,
    "data-model"
)]
fn pipeline_the_separate_model_fills_only_a_missing_model(
    #[case] fields: &str,
    #[case] expected: &str,
) {
    let args = passthrough_args(&object(fields), Some("anthropic.claude")).unwrap();
    assert_eq!(args.model, expected);
    assert!(args.extra.is_empty());
}

#[test]
fn pipeline_named_keys_leave_the_rest_to_the_kwargs() {
    let data = object(
        r#"{
            "method": "GET",
            "endpoint": "models",
            "model": "my-model",
            "request_headers": {"x-client": "pipeline"},
            "litellm_call_id": "call-1"
        }"#,
    );
    let args = passthrough_args(&data, None).unwrap();
    let headers = vec![("x-client".to_owned(), "pipeline".to_owned())];
    assert_eq!(args.request_headers, Some(headers));
    assert_eq!(args.extra, object(r#"{"litellm_call_id": "call-1"}"#));
}
