use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{build, listed, swap};

pub(super) const TUNED: &str = r#"[{"model_name":"tuned","litellm_params":{"model":"openai/x"},
    "model_info":{"id":"ft:demo","litellm_provider":"openai"}}]"#;

#[rstest]
#[case::bare_capabilities(
    "o3-demo",
    "azure_ai/o3-demo",
    r#"{"o3-demo":{"litellm_provider":"azure_ai","mode":"chat",
        "supports_function_calling":true,"supports_response_schema":true}}"#,
    "tools audio response_format reasoning_effort"
)]
#[case::studio_gpt5(
    "o3-gpt-5",
    "azure_ai/o3-gpt-5",
    r#"{"azure_ai/o3-gpt-5":{"litellm_provider":"azure_ai","mode":"chat"}}"#,
    "tools response_format reasoning_effort verbosity"
)]
#[case::responses_audio(
    "azure_ai/responses/demo-audio",
    "azure_ai/responses/demo-audio",
    r#"{"azure_ai/responses/demo-audio":{"litellm_provider":"azure_ai","mode":"chat"}}"#,
    "top_p tools audio response_format audio"
)]
fn follow_studio_params(
    #[case] learned: &str,
    #[case] model: &str,
    #[case] current: &str,
    #[case] expected: &str,
) {
    let old = format!(r#"{{"{learned}":{{"litellm_provider":"openai","mode":"chat"}}}}"#);
    let router = build("[]", &old);
    swap(&router, current);
    let markers = [
        "top_p",
        "tools",
        "tool_choice",
        "audio",
        "response_format",
        "user",
        "reasoning_effort",
        "verbosity",
    ];
    check_markers(listed(&router, model, None), &markers, expected);
}

pub(super) fn check_markers(mut params: Vec<Json>, markers: &[&str], expected: &str) {
    params.retain(|key| matches!(key, Json::Text(text) if markers.contains(&text.as_str())));
    let names = expected.split(' ').map(|name| Json::Text(name.to_owned()));
    assert_eq!(params, names.collect::<Vec<_>>());
}

#[rstest]
#[case::openrouter("openrouter", ["user", "reasoning_effort", "thinking"])]
#[case::deepseek("deepseek", ["user", "thinking", "reasoning_effort"])]
fn follow_registered_params(#[case] host: &str, #[case] tail: [&str; 3]) {
    let router = build(TUNED, "{}");
    let row = format!(r#"{{"{host}/ft:demo":{{"litellm_provider":"{host}","mode":"chat"}}}}"#);
    swap(&router, &row);
    let params = listed(&router, "ft:demo", Some(host));
    assert!(params.ends_with(&tail.map(|name| Json::Text(name.to_owned()))));
}
