#![cfg(test)]

use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::{Shape, provider_shape, restore_choice};

#[rstest]
#[case::openai("openai", Shape::OpenAiSdk)]
#[case::custom("custom_openai", Shape::OpenAiSdk)]
#[case::cerebras("cerebras", Shape::OpenAiSdk)]
#[case::baseten("baseten", Shape::OpenAiSdk)]
#[case::deepinfra("deepinfra", Shape::OpenAiSdk)]
#[case::perplexity("perplexity", Shape::OpenAiSdk)]
#[case::nvidia("nvidia_nim", Shape::OpenAiSdk)]
#[case::registry("veniceai", Shape::OpenAiSdk)]
#[case::deepseek("deepseek", Shape::Provider)]
#[case::groq("groq", Shape::Provider)]
#[case::fireworks("fireworks_ai", Shape::Provider)]
#[case::together("together_ai", Shape::Provider)]
#[case::hosted("hosted_vllm", Shape::Provider)]
#[case::mistral("mistral", Shape::Provider)]
fn provider_dispatch_precedes_compatibility(#[case] slug: &str, #[case] expected: Shape) {
    let registry = JSONProviderRegistry::load();
    assert_eq!(provider_shape(slug, "model", &registry, false), expected);
}

#[test]
fn experimental_http_handler_bypasses_the_sdk() {
    let registry = JSONProviderRegistry::load();
    assert_eq!(
        provider_shape("cerebras", "model", &registry, true),
        Shape::Provider
    );
}

#[rstest]
#[case::fallback("mistral", Shape::OpenAiSdk)]
#[case::dedicated("groq", Shape::Provider)]
fn fine_tuned_chat_model_selects_the_sdk_after_dedicated_handlers(
    #[case] slug: &str,
    #[case] expected: Shape,
) {
    let registry = JSONProviderRegistry::load();
    let model = "ft:gpt-3.5-turbo:org:custom";
    assert_eq!(provider_shape(slug, model, &registry, false), expected);
}

#[rstest]
#[case::placeholder(r#"{"refusal":null}"#, "null")]
#[case::explicit_refusal(r#"{"refusal":"declined"}"#, r#"{"refusal":"declined"}"#)]
#[case::other_key(r#"{"trace":null}"#, r#"{"trace":null}"#)]
#[case::extra_fields(r#"{"refusal":null,"trace":1}"#, r#"{"refusal":null,"trace":1}"#)]
fn only_the_empty_refusal_holder_becomes_null(#[case] input: &str, #[case] expected: &str) {
    let raw = format!(r#"{{"message":{{"provider_specific_fields":{input}}}}}"#);
    let mut choice: JsonObject = serde_json::from_str(&raw).unwrap();
    restore_choice(&mut choice, Shape::Provider);
    let wanted = format!(
        r#"{{"message":{{"provider_specific_fields":{expected},"content":null,"function_call":null,"tool_calls":null}}}}"#
    );
    assert_eq!(choice, serde_json::from_str::<JsonObject>(&wanted).unwrap());
}
