#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use betterlite_core::openai_pricing::{
    CompletionCost as OpenAiCompletionCost, CompletionCostRequest as OpenAiCostRequest,
    CostedResponse,
};
use betterlite_core::routes::CallType;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::response_events::{ReplyBody, ResponsesReply};
use betterlite_openai::videos::reply::VideoObject;
use betterlite_vertex::vertex_relay_metadata::types::{
    CompletionCost as VertexCompletionCost, CompletionCostRequest as VertexCostRequest,
    CompletionResponse, CustomLlmProvider,
};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::CountingBilling;
use crate::cost_estimate_route::testing::service_from;
use crate::pass_through_logging::gemini_passthrough_logging::cost::{
    CostRequest, CostResponse, PassthroughCompletionCost,
};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::passthrough_runtime::cost::B068Costs;

// B068's cost port over the bundled catalog, the same service the runtime prices a pass-through reply with.
fn costs() -> B068Costs {
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog asset loads");
    B068Costs {
        service: Arc::new(service_from(&asset).expect("the cost service builds")),
        counter: Arc::new(CountingBilling(AtomicUsize::new(0))),
    }
}

fn responses_reply(response: ReplyBody) -> ResponsesReply {
    ResponsesReply {
        response,
        headers: IndexMap::new(),
        additional_headers: IndexMap::new(),
    }
}

fn video_request(video: &VideoObject) -> CostRequest<'_> {
    CostRequest {
        response: CostResponse::Video(video),
        model: "sora-2",
        custom_llm_provider: "openai",
        vertex_location: None,
        call_type: CallType::CreateVideo,
    }
}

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

#[rstest::rstest]
#[case::typed(true)]
#[case::lax(false)]
fn a_responses_reply_with_tokens_is_priced(#[case] typed: bool) {
    let costs = costs();
    let text = r#"{"id":"resp-1","created_at":0,"output":[],"usage":{"input_tokens":1000,"output_tokens":500,"total_tokens":1500}}"#;
    let reply = if typed {
        let body: ResponsesApiResponse =
            serde_json::from_str(text).expect("the typed responses fixture decodes");
        responses_reply(ReplyBody::Typed(Box::new(body)))
    } else {
        let body: IndexMap<String, Json> =
            serde_json::from_str(text).expect("the lax responses fixture decodes");
        responses_reply(ReplyBody::Lax(body))
    };
    let request = OpenAiCostRequest {
        response: CostedResponse::Responses(&reply),
        model: "gpt-4o",
        custom_llm_provider: "openai",
        call_type: CallType::Responses,
    };
    let cost = OpenAiCompletionCost::completion_cost(&costs, &request)
        .expect("a Responses reply with usage prices");
    assert!(
        cost > Decimal::ZERO,
        "the reply's input and output tokens are charged, not an empty default: {cost}"
    );
}

#[test]
fn a_video_reply_with_a_duration_is_priced() {
    let costs = costs();
    let video: VideoObject = serde_json::from_str(
        r#"{"id":"video-1","object":"video","status":"completed","model":"sora-2","seconds":"4","usage":{"duration_seconds":4}}"#,
    )
    .expect("the video fixture decodes");
    let cost = PassthroughCompletionCost::completion_cost(&costs, &video_request(&video))
        .expect("a video reply with a duration prices");
    assert_eq!(
        cost,
        Decimal::new(4, 1),
        "four seconds at sora-2's 0.1 per second: {cost}"
    );
    let fallback: VideoObject = serde_json::from_str(
        r#"{"id":"video-2","object":"video","status":"completed","model":"sora-2","seconds":"4","usage":{"video_resolution":"720p"}}"#,
    )
    .expect("the fallback video fixture decodes");
    let fallback_cost =
        PassthroughCompletionCost::completion_cost(&costs, &video_request(&fallback))
            .expect("a video reply whose usage lacks a duration prices from its seconds");
    assert_eq!(
        fallback_cost,
        Decimal::new(4, 1),
        "duration_usage(video) supplies the four seconds: {fallback_cost}"
    );
}
