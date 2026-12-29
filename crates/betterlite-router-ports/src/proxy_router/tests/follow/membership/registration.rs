use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{NIGHT, build, price, registered, swap};
use crate::proxy_router::parameters::refresh_name;

#[rstest]
#[case::declared("gpt-41", "custom")]
#[case::responses("responses/gpt-41", "custom")]
#[case::identifier("other", "azure/gpt-41")]
fn follow_shared_alias(#[case] model: &str, #[case] id: &str) {
    let entries = format!(
        r#"[
        {{"model_name":"night","litellm_params":{{"model":"openrouter/gpt-4.1"}},
          "model_info":{{"id":"night-id","off_peak_pricing":{{"input_cost_per_token":1}}}}}},
        {{"model_name":"service","litellm_params":{{"model":"{model}","custom_llm_provider":"azure"}},
          "model_info":{{"id":"{id}","supports_reasoning":true}}}}
    ]"#
    );
    let router = build(&entries, "{}");
    swap(
        &router,
        r#"{
        "openrouter/gpt-4.1":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
        "gpt-4.1":{"litellm_provider":"vertex_ai-chat-models","mode":"chat","supports_reasoning":false}
    }"#,
    );
    assert_eq!(
        price(&registered(&router, "night-id")),
        Decimal::from(2_u32)
    );
    assert_eq!(
        registered(&router, "azure/gpt-41")["supports_reasoning"],
        Json::Bool(true)
    );
    assert_eq!(
        registered(&router, "gpt-4.1")["supports_reasoning"],
        Json::Bool(false)
    );
}

#[test]
fn follow_responses_registration_order() {
    let router = build(
        &NIGHT.replace("openrouter/fresh", "responses/striped-demo"),
        r#"{"responses/striped-demo":{"litellm_provider":"vertex_ai-chat-models","mode":"chat"}}"#,
    );
    swap(
        &router,
        r#"{
            "responses/striped-demo":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2},
            "Striped-demo":{"litellm_provider":"vertex_ai-chat-models","mode":"chat","input_cost_per_token":8}
        }"#,
    );
    let provider = Json::Text("openrouter".to_owned());
    assert_eq!(
        registered(&router, "responses/striped-demo")["litellm_provider"],
        provider
    );
    assert_eq!(
        registered(&router, "striped-demo")["litellm_provider"],
        provider
    );
    let original = registered(&router, "Striped-demo");
    assert_eq!(
        original["litellm_provider"],
        Json::Text("vertex_ai-chat-models".to_owned())
    );
    assert_eq!(price(&original), Decimal::from(8_u32));
}

#[test]
fn registration_inference_order() {
    let mut catalog = ModelCatalog::default();
    refresh_name(&mut catalog, "x", Some("cohere_chat"));
    assert!(!catalog.entries.contains_key("x"));
    refresh_name(&mut catalog, "openrouter/x", Some("openrouter"));
    assert_eq!(
        catalog.entries["x"].fields.metadata.litellm_provider,
        "openrouter"
    );
    refresh_name(&mut catalog, "x", Some("openai"));
    refresh_name(&mut catalog, "openrouter/x", Some("openrouter"));
    assert_eq!(
        catalog.entries["x"].fields.metadata.litellm_provider,
        "openai"
    );
    refresh_name(&mut catalog, "openrouter/mistral/x", Some("openrouter"));
    assert!(!catalog.entries.contains_key("mistral/x"));
}
