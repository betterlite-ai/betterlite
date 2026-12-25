#![cfg(test)]

use std::sync::Arc;

use betterlite_config::vertex::{GeminiThinkingSettings, VertexDispatchSettings};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_openai::chat_content::RefuseDownloads;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use betterlite_vertex::gemini_request::body::{BodyInput, transform};
use betterlite_vertex::model_policy::capabilities::VertexCapabilityProvider;

use crate::live_catalog::tests::store_over;
use crate::vertex_dispatch::convert;
use crate::vertex_dispatch::options::mapped_options;
use crate::vertex_dispatch::runtime::CatalogLookup;

fn catalog() -> ModelCatalog {
    ModelCatalog::parse(b"{}", UnknownFields::Reject).expect("the catalog parses")
}

fn options_of(parsed: &ChatRequest) -> Object {
    let converted = convert::options(parsed).expect("the options encode");
    serde_json::from_value(serde_json::to_value(&converted).expect("the options re-encode"))
        .expect("the options are an object")
}

fn options(source: &[u8]) -> Object {
    options_of(&ChatRequest::parse(source).expect("the request parses"))
}

fn mapped(source: &[u8], settings: &VertexDispatchSettings) -> Object {
    mapped_options(&options(source), "gemini-2.5-flash", settings, &catalog())
        .expect("the options map")
}

fn integer(object: &Object, name: &str) -> Option<i64> {
    match object.get(name) {
        Some(Json::Number(number)) => number.as_i64(),
        _ => None,
    }
}

// the chat route's options reach Gemini mapped: max_tokens becomes max_output_tokens, the OpenAI tool wrapper becomes the grouped declarations and the mode becomes the tool config
#[test]
fn the_chat_route_maps_openai_options_to_gemini_fields() {
    let mapped = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"max_tokens":16,"tools":[{"type":"function","function":{"name":"get_weather","parameters":{"type":"object","properties":{"city":{"type":"string"}}}}}],"tool_choice":"auto"}"#,
        &VertexDispatchSettings::default(),
    );
    assert_eq!(integer(&mapped, "max_output_tokens"), Some(16));
    assert_eq!(mapped.get("max_tokens"), None);
    let Some(Json::List(tools)) = mapped.get("tools") else {
        panic!("the tools are a Gemini list");
    };
    let Some(Json::Object(first)) = tools.first() else {
        panic!("the first tool is an object");
    };
    assert_eq!(first.get("type"), None);
    let Some(Json::List(declarations)) = first.get("function_declarations") else {
        panic!("the declarations are grouped");
    };
    let Some(Json::Object(declaration)) = declarations.first() else {
        panic!("the declaration is an object");
    };
    assert_eq!(
        declaration.get("name").and_then(Json::as_str),
        Some("get_weather")
    );
    let Some(Json::Object(choice)) = mapped.get("tool_choice") else {
        panic!("the mode becomes a Gemini tool config");
    };
    let Some(Json::Object(calling)) = choice.get("functionCallingConfig") else {
        panic!("the config names its calling mode");
    };
    assert_eq!(calling.get("mode").and_then(Json::as_str), Some("AUTO"));
}

// B1309's configured budgets reach the mapper, so a low reasoning effort uses the environment's low budget
#[test]
fn the_configured_thinking_budget_reaches_the_mapped_options() {
    let settings = VertexDispatchSettings {
        thinking: GeminiThinkingSettings {
            budgets: [128, 1, 128, 512, 4242, 2048, 4096, 0],
            default_thinking_level_low: false,
        },
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: None,
        gemini_api_base: None,
        generic_api_key: None,
        environment_key: None,
        palm_api_key: None,
    };
    let mapped = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"reasoning_effort":"low"}"#,
        &settings,
    );
    let Some(Json::Object(thinking)) = mapped.get("thinkingConfig") else {
        panic!("the effort maps to a thinking config");
    };
    assert_eq!(integer(thinking, "thinkingBudget"), Some(4242));
    assert_eq!(thinking.get("includeThoughts"), Some(&Json::Bool(true)));
}

// LiteLLM's add_provider_specific_params_to_optional_params forwards every option its OpenAI mapper does not know
#[test]
fn provider_specific_options_survive_the_mapping() {
    let mapped = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"cached_content":"","safety_settings":[{"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"BLOCK_NONE"}]}"#,
        &VertexDispatchSettings::default(),
    );
    assert_eq!(
        mapped.get("cached_content"),
        Some(&Json::Text(String::new()))
    );
    let Some(Json::List(safety)) = mapped.get("safety_settings") else {
        panic!("the caller's safety settings stay a list");
    };
    assert_eq!(safety.len(), 1);
}

// LiteLLM's add_provider_specific_params_to_optional_params skips every provider option additional_drop_params names
#[tokio::test]
async fn additional_drop_params_keeps_a_named_provider_option_out_of_the_body() {
    let kept = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"safety_settings":[{"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"BLOCK_NONE"}]}"#,
        &VertexDispatchSettings::default(),
    );
    assert!(kept.contains_key("safety_settings"));
    let dropped = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"safety_settings":[{"category":"HARM_CATEGORY_HATE_SPEECH","threshold":"BLOCK_NONE"}],"additional_drop_params":["safety_settings"]}"#,
        &VertexDispatchSettings::default(),
    );
    assert_eq!(dropped.get("safety_settings"), None);
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).expect("the messages parse");
    let litellm_params = Object::new();
    let kept_body = upstream_body(&messages, &kept, &litellm_params).await;
    assert!(kept_body.get("safetySettings").is_some());
    let dropped_body = upstream_body(&messages, &dropped, &litellm_params).await;
    assert_eq!(dropped_body.get("safetySettings"), None);
}

// LiteLLM drops a named option before the OpenAI mapper, so a dropped top_k never becomes generationConfig.top_k
#[tokio::test]
async fn additional_drop_params_drops_an_openai_mapped_option_before_mapping() {
    let messages: Vec<Message> =
        serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).expect("the messages parse");
    let litellm_params = Object::new();
    let kept = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"top_k":40}"#,
        &VertexDispatchSettings::default(),
    );
    let kept_body = upstream_body(&messages, &kept, &litellm_params).await;
    assert_eq!(mapped_top_k(&kept_body), Some(40));
    let dropped = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"top_k":40,"additional_drop_params":["top_k"]}"#,
        &VertexDispatchSettings::default(),
    );
    let dropped_body = upstream_body(&messages, &dropped, &litellm_params).await;
    assert_eq!(mapped_top_k(&dropped_body), None);
}

fn mapped_top_k(body: &Object) -> Option<i64> {
    let Some(Json::Object(config)) = body.get("generationConfig") else {
        return None;
    };
    integer(config, "top_k")
}

async fn upstream_body(messages: &[Message], options: &Object, litellm_params: &Object) -> Object {
    let lookup = CatalogLookup {
        model_cost: store_over(Arc::new(catalog())),
    };
    let input = BodyInput {
        provider: VertexCapabilityProvider::VertexAi,
        model: "gemini-2.5-flash",
        messages,
        optional_params: options,
        litellm_params,
        cached_content: None,
        modify_params: false,
        schema_template: None,
    };
    transform(&input, &lookup, &RefuseDownloads)
        .await
        .expect("the upstream body builds")
        .body
}

// LiteLLM's request builder pops extra_body out of the options and merges it into the body, so the mapping keeps it
#[test]
fn extra_body_survives_the_mapping() {
    let mapped = mapped(
        br#"{"messages":[{"role":"user","content":"hi"}],"extra_body":{"labels":{"team":"oracle"}}}"#,
        &VertexDispatchSettings::default(),
    );
    let Some(Json::Object(extra)) = mapped.get("extra_body") else {
        panic!("the extra body stays in the options");
    };
    let Some(Json::Object(labels)) = extra.get("labels") else {
        panic!("the labels stay");
    };
    assert_eq!(labels.get("team").and_then(Json::as_str), Some("oracle"));
}

// LiteLLM's is_explicitly_disabled_factory reads supports_min_reasoning_effort, so the catalog decides the minimal level
#[test]
fn the_catalog_flag_decides_whether_minimal_effort_is_a_level() {
    let catalog = ModelCatalog::parse(
        br#"{
            "gemini-3-flash": {"supports_minimal_reasoning_effort": true},
            "gemini-3-flash-optout": {"supports_minimal_reasoning_effort": false}
        }"#,
        UnknownFields::Reject,
    )
    .expect("the catalog parses");
    let settings = VertexDispatchSettings::default();
    let supported = mapped_options(
        &options(br#"{"messages":[{"role":"user","content":"hi"}],"reasoning_effort":"minimal"}"#),
        "gemini-3-flash",
        &settings,
        &catalog,
    )
    .expect("the supported model maps");
    assert_eq!(thinking_level(&supported).as_deref(), Some("minimal"));
    let opted_out = mapped_options(
        &options(br#"{"messages":[{"role":"user","content":"hi"}],"reasoning_effort":"minimal"}"#),
        "gemini-3-flash-optout",
        &settings,
        &catalog,
    )
    .expect("the opted-out model maps");
    assert_eq!(thinking_level(&opted_out).as_deref(), Some("low"));
}

// litellm_settings.enable_gemini_default_thinking_level_low turns explicit thinking into the Gemini 3 default level
#[test]
fn the_configured_default_low_flag_reaches_the_thinking_level() {
    let catalog = ModelCatalog::parse(
        br#"{"gemini-3-flash": {"supports_minimal_reasoning_effort": true}}"#,
        UnknownFields::Reject,
    )
    .expect("the catalog parses");
    let settings = VertexDispatchSettings {
        thinking: GeminiThinkingSettings {
            budgets: [128, 1, 128, 512, 1024, 2048, 4096, 0],
            default_thinking_level_low: true,
        },
        project: None,
        location: None,
        credentials: None,
        generic_api_base: None,
        vertex_api_base: None,
        gemini_api_base: None,
        generic_api_key: None,
        environment_key: None,
        palm_api_key: None,
    };
    let mapped = mapped_options(
        &options(br#"{"messages":[{"role":"user","content":"hi"}],"thinking":{"type":"enabled"}}"#),
        "gemini-3-flash",
        &settings,
        &catalog,
    )
    .expect("the thinking parameter maps");
    assert_eq!(thinking_level(&mapped).as_deref(), Some("minimal"));
}

fn thinking_level(mapped: &Object) -> Option<String> {
    let Some(Json::Object(thinking)) = mapped.get("thinkingConfig") else {
        return None;
    };
    thinking
        .get("thinkingLevel")
        .and_then(Json::as_str)
        .map(str::to_owned)
}

// LiteLLM raises UnsupportedParamsError for a mode it cannot map, and the seam keeps the cause typed
#[test]
fn an_unsupported_tool_choice_is_the_callers_400() {
    let parsed = ChatRequest::parse(
        br#"{"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"get_weather"}}],"tool_choice":"sometimes"}"#,
    )
    .expect("the request parses");
    let failure = mapped_options(
        &options_of(&parsed),
        "gemini-2.5-flash",
        &VertexDispatchSettings::default(),
        &catalog(),
    )
    .expect_err("an unknown mode is refused");
    let VertexChatFailure::Rejected {
        status,
        kind,
        message,
    } = failure
    else {
        panic!("a bad option is a rejection");
    };
    assert_eq!(status, 400);
    assert_eq!(kind, VertexRejection::Body);
    assert!(message.contains("tool_choice must be"));
}
