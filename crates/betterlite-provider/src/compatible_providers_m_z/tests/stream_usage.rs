#![cfg(test)]

use betterlite_prompts::arguments::json::Json;
use rstest::rstest;

use super::{body, chat, deployment, object};

// get_stream_options runs only behind _complete_custom_openai and asks for usage only from an OpenAI base
#[rstest]
#[case::maritalk_native("maritalk", "https://mock.test/v1", "false", None, None)]
#[case::morph_custom_base("morph", "https://morph.test/v1", "false", None, None)]
#[case::morph_openai_base("morph", "https://api.openai.com/v1", "false", None, Some(true))]
#[case::moonshot_keeps(
    "moonshot",
    "https://api.openai.com/v1",
    "false",
    Some(false),
    Some(false)
)]
#[case::morph_experimental("morph", "https://api.openai.com/v1", "true", None, None)]
fn a_stream_gets_the_sdk_usage_default_only_on_an_openai_base(
    #[case] slug: &str,
    #[case] base: &str,
    #[case] experimental: &str,
    #[case] given: Option<bool>,
    #[case] expected: Option<bool>,
) {
    let source = if slug == "maritalk" {
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n"
    } else {
        ""
    };
    let environment = [("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER", experimental)];
    let params = format!(r#"{{"model":"{slug}-model","api_base":"{base}","api_key":"key"}}"#);
    let asked = given.map_or(String::new(), |usage| {
        format!(r#","stream_options":{{"include_usage":{usage}}}"#)
    });
    let request =
        format!(r#"{{"stream":true,"messages":[{{"role":"user","content":"hi"}}]{asked}}}"#);
    let selected = deployment(source, &environment, &params);
    let sent = body(&chat(slug, &selected, &request, true));
    let usage = sent
        .get("stream_options")
        .map(|options| object(options)["include_usage"].clone());
    assert_eq!(usage, expected.map(Json::Bool));
}
