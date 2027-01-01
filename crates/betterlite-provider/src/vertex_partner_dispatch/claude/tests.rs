#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::tests::production_handlers;
use super::VertexClaudeConfig;
use super::request::prepare;
use betterlite_anthropic::chat_call::ChatOutcome;
use betterlite_anthropic::chat_call::config::{ChatConfig as _, TransformRequest};
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::request::BillingHeader;
use betterlite_anthropic::response::wire::ResponseEnvelope;
use betterlite_anthropic::usage::{AnthropicUsage, CompletionTokensDetails, PromptTokensDetails};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_execution::http::headers::Headers as Protected;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;

use super::super::{HandlerCall, VertexPartnerResult};

#[tokio::test]
async fn claude_config_preserves_prepared_body_and_headers() {
    let body = IndexMap::from([(
        String::from("anthropic_version"),
        Json::Text(String::from("vertex-2023-10-16")),
    )]);
    let headers = AnthropicHeaders {
        values: IndexMap::from([(String::from("anthropic-beta"), String::from("tools"))]),
    };
    let config = VertexClaudeConfig {
        model: "claude-sonnet-4-6",
        body: body.clone(),
        headers: headers.clone(),
    };
    let params = IndexMap::new();
    let request = TransformRequest {
        model: "claude-sonnet-4-6",
        custom_llm_provider: Some("vertex_ai"),
        messages: &[],
        optional_params: &params,
        litellm_params: &params,
        headers: &headers,
        billing_header: BillingHeader::Strip,
    };
    assert_eq!(config.transform_request(&request).unwrap(), body);
    assert_eq!(
        config.async_transform_request(&request).await.unwrap(),
        body
    );
    let synchronous = config.transform_outcome(&request).unwrap();
    assert_eq!(synchronous.body, body);
    assert_eq!(synchronous.headers.values, headers.values);
    let asynchronous = config.async_transform_outcome(&request).await.unwrap();
    assert_eq!(asynchronous.body, body);
    assert_eq!(asynchronous.headers.values, headers.values);
}

fn partner_envelope() -> ResponseEnvelope {
    let mut envelope = ResponseEnvelope::new(String::from("msg_partner_claude"));
    envelope.model = Some(String::from("claude-sonnet-4-6"));
    envelope.usage = Some(AnthropicUsage {
        prompt_tokens: 3,
        completion_tokens: 2,
        total_tokens: 5,
        prompt_tokens_details: PromptTokensDetails {
            text: 3,
            cached: 0,
            cache_creation: 0,
            cache_write: 0,
            audio: Some(1),
            image: Some(1),
            video: Some(1),
            cache_creation_details: None,
        },
        completion_tokens_details: CompletionTokensDetails {
            reasoning: Some(0),
            text: Some(2),
            accepted_prediction: Some(1),
            rejected_prediction: Some(1),
            audio: Some(1),
            image: Some(1),
            video: Some(1),
        },
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        iterations: None,
        inference_geo: None,
        speed: None,
        service_tier: None,
        server_tool_use: None,
    });
    envelope
}

fn client() -> ProxiedClient {
    let proxy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("an empty proxy environment resolves"),
    );
    ProxiedClient::outbound(&proxy).expect("the proxy client builds")
}

fn partner_call(params: &str) -> HandlerCall {
    let messages: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"Say hello."}]"#)
            .expect("the fixture is one user message");
    HandlerCall {
        snapshot: Arc::default(),
        litellm_params: Object::new(),
        model: String::from("claude-sonnet-4-6"),
        messages,
        optional_params: serde_json::from_str(params).expect("the test params are an object"),
        url: String::from(
            "https://partner.example/v1/projects/partner-project/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-6:rawPredict",
        ),
        access_token: SecretString::from(String::from("partner-token")),
        text_headers: Protected::new(),
        headers: BTreeMap::new(),
        timeout: None,
    }
}

// LiteLLM's Anthropic transform maps stream only when it is true, so a non-streaming body carries no stream key
#[tokio::test]
async fn the_claude_body_preparation_drops_the_stream_flag() {
    let request = partner_call(r#"{"stream": false, "anthropic_version": "vertex-2023-10-16"}"#);
    let prepared = prepare(&client(), &request, &production_handlers())
        .await
        .expect("the claude body prepares");
    assert!(!prepared.body.contains_key("stream"));
}

#[test]
fn claude_reply_keeps_only_the_vertex_usage_details() {
    let envelope = partner_envelope();
    let result = super::finish(ChatOutcome::Reply(Box::new(envelope))).expect("the reply converts");
    let VertexPartnerResult::Chat(response) = result else {
        panic!("a reply outcome becomes a chat response");
    };
    assert_eq!(
        response.usage.completion_tokens_details,
        Some(BTreeMap::from([
            (String::from("reasoning_tokens"), Some(0_u64)),
            (String::from("text_tokens"), Some(2_u64)),
        ]))
    );
    assert_eq!(
        response.usage.prompt_tokens_details,
        Some(BTreeMap::from([
            (String::from("cache_creation_tokens"), Some(0_u64)),
            (String::from("cache_write_tokens"), Some(0_u64)),
            (String::from("cached_tokens"), Some(0_u64)),
            (String::from("text_tokens"), Some(3_u64)),
        ]))
    );
}

#[tokio::test]
async fn vertex_claude_follows_a_swapped_cost_map() {
    let store = CatalogStore::default();
    let handlers = production_handlers();
    let transport = client();
    let mut call = partner_call(r#"{"output_config":{"effort":"high"}}"#);
    call.snapshot = store.load();
    let before = prepare(&transport, &call, &handlers).await.unwrap();
    assert_eq!(
        before.body.get("max_tokens"),
        Some(&Json::Number(Number::from(4096_u32)))
    );
    assert!(before.body.contains_key("output_config"));

    let bytes = br#"{"claude-sonnet-4-6":{"litellm_provider":"vertex_ai","mode":"chat","max_output_tokens":733,"supports_output_config":true,"supports_sampling_params":false}}"#;
    store.store(Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    }));
    call.snapshot = store.load();
    let after = prepare(&transport, &call, &handlers).await.unwrap();
    assert_eq!(
        after.body.get("max_tokens"),
        Some(&Json::Number(Number::from(733_u32)))
    );
    assert!(after.body.contains_key("output_config"));
    assert!(!format!("{call:?}").contains("supports_sampling_params"));
    call.optional_params
        .insert("top_k".to_owned(), serde_json::json!(4_u32));
    let failure = prepare(&transport, &call, &handlers).await.err().unwrap();
    assert_eq!(failure.status_code, 400);
    assert!(failure.message.contains("top_k"));
}
