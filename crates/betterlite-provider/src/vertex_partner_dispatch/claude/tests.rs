#![cfg(test)]

use std::collections::BTreeMap;

use super::VertexClaudeConfig;
use betterlite_anthropic::chat_call::ChatOutcome;
use betterlite_anthropic::chat_call::config::{ChatConfig as _, TransformRequest};
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::request::BillingHeader;
use betterlite_anthropic::response::wire::ResponseEnvelope;
use betterlite_anthropic::usage::{AnthropicUsage, CompletionTokensDetails, PromptTokensDetails};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::VertexPartnerResult;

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
