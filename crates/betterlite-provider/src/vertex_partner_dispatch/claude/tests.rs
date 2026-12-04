#![cfg(test)]

use super::VertexClaudeConfig;
use betterlite_anthropic::chat_call::config::{ChatConfig as _, TransformRequest};
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::request::BillingHeader;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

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
