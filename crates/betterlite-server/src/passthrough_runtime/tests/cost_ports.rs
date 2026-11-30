#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_core::routes::CallType;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_vertex::vertex_relay_metadata::types::{
    CompletionCost as VertexCompletionCost, CompletionCostRequest as VertexCostRequest,
    CompletionResponse, CustomLlmProvider,
};
use rust_decimal::Decimal;

use super::costs;
use crate::pass_through_logging::gemini_passthrough_logging::cost::{
    CostRequest, CostResponse, PassthroughCompletionCost,
};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};

// The OpenAI chat shape the payload builder prices: usage, model and provider come from the reply.
#[test]
fn a_chat_reply_with_tokens_is_priced_through_the_response_cost_service() {
    let body: Json = serde_json::from_str(
        r#"{"id":"chat-1","model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#,
    )
    .expect("the chat fixture decodes");
    let request = ResponseCostRequest {
        response: &body,
        model: "gpt-4o",
        custom_llm_provider: Some("openai"),
        custom_pricing: Some(false),
        router_model_id: None,
    };
    let cost =
        ResponseCostService::completion_cost(&costs(), &request).expect("a chat reply prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

// B3637's Gemini completion shape: the reply's usage read off its logged body.
#[test]
fn a_gemini_completion_reply_with_tokens_is_priced() {
    let body: Json = serde_json::from_str(
        r#"{"model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#,
    )
    .expect("the completion fixture decodes");
    let request = CostRequest {
        response: CostResponse::Completion(&body),
        model: "gpt-4o",
        custom_llm_provider: "openai",
        vertex_location: None,
        call_type: CallType::Completion,
    };
    let cost = PassthroughCompletionCost::completion_cost(&costs(), &request)
        .expect("a completion prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

// B3639's port over the same service: the reply's usage, model, provider and region price it.
#[test]
fn a_vertex_predict_reply_with_tokens_is_priced() {
    let response = CompletionResponse {
        id: None,
        model: None,
        usage: Some(CostUsage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            total_tokens: 1500,
            prompt_details: None,
            completion_details: None,
            cache_read_tokens: None,
            numeric_extras: BTreeMap::new(),
        }),
    };
    let request = VertexCostRequest {
        response: &response,
        model: "gemini-3-flash-preview",
        custom_llm_provider: CustomLlmProvider::VertexAi,
        vertex_location: None,
    };
    let cost =
        VertexCompletionCost::completion_cost(&costs(), &request).expect("a predict reply prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}
