use super::super::rates::usage_from_body;
use crate::pass_through_logging::gemini_passthrough_logging::cost::{CostRequest, CostResponse};
use crate::pass_through_logging::response_costing::ResponseCostRequest;
use betterlite_core::cost::call_price::CustomCostPerToken;
use betterlite_core::cost::special::request::VideoUsage;
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::openai_pricing::CompletionCostRequest as OpenAiCostRequest;
use betterlite_core::openai_pricing::CostedResponse;
use betterlite_core::routes::CallType;
use betterlite_logging::fields::usage::Usage;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::EmbeddingUsage;
use betterlite_openai::response_events::ReplyBody;
use betterlite_vertex::vertex_relay_metadata::types::CompletionCostRequest as VertexCostRequest;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize;

// The four request shapes the pass-through ports price, each answering the fields B068 needs.
pub(super) trait ChargeSource {
    fn kind(&self) -> ResponseKind {
        ResponseKind::Chat
    }
    fn model(&self) -> &str;
    fn provider(&self) -> Option<&str>;
    fn call_type(&self) -> CallType {
        CallType::Completion
    }
    fn vertex_location(&self) -> Option<&str> {
        None
    }
    fn usage(&self) -> Usage;
    // The reply's own usage view, so a Responses call prices through LiteLLM's conversion of its token counts.
    fn responses_usage(&self) -> Option<BillingUsage<'_>> {
        None
    }
    // The video reply's usage map, read as the typed fields the video charge takes.
    fn video_usage(&self) -> Option<VideoUsageFields> {
        None
    }
    // completion_cost's service_tier argument, which only the stream fallback passes
    fn service_tier(&self) -> Option<&str> {
        None
    }
    // completion_cost's custom_cost_per_token argument, which only the Lens charge passes
    fn custom_cost_per_token(&self) -> Option<CustomCostPerToken> {
        None
    }
}

// inference.completion_charge: the analysis reply under its own model, or under its one deployment's custom rates
pub(super) struct LensReply<'reply> {
    pub(super) model: &'reply str,
    pub(super) usage: Usage,
    pub(super) custom: Option<CustomCostPerToken>,
}

impl ChargeSource for LensReply<'_> {
    fn model(&self) -> &str {
        self.model
    }
    fn provider(&self) -> Option<&str> {
        None
    }
    fn usage(&self) -> Usage {
        self.usage.clone()
    }
    fn custom_cost_per_token(&self) -> Option<CustomCostPerToken> {
        self.custom
    }
}

// B8930's model-name fallback: LiteLLM prices ModelResponse(usage=...) under the frame's model and service tier
pub(super) struct StreamUsage<'frame> {
    pub(super) usage: &'frame Usage,
    pub(super) model: &'frame str,
    pub(super) service_tier: Option<&'frame str>,
}

impl ChargeSource for StreamUsage<'_> {
    fn model(&self) -> &str {
        self.model
    }
    fn provider(&self) -> Option<&str> {
        None
    }
    fn usage(&self) -> Usage {
        self.usage.clone()
    }
    fn service_tier(&self) -> Option<&str> {
        self.service_tier
    }
}

impl ChargeSource for ResponseCostRequest<'_> {
    fn model(&self) -> &str {
        self.model
    }
    fn provider(&self) -> Option<&str> {
        self.custom_llm_provider
    }
    fn usage(&self) -> Usage {
        usage_from_body(self.response)
    }
}

impl ChargeSource for CostRequest<'_> {
    fn kind(&self) -> ResponseKind {
        match &self.response {
            CostResponse::Completion(_) => ResponseKind::Chat,
            CostResponse::Video(_) => ResponseKind::Other,
        }
    }
    fn model(&self) -> &str {
        match &self.response {
            CostResponse::Completion(_) => self.model,
            CostResponse::Video(video) => video.model.as_deref().unwrap_or(self.model),
        }
    }
    fn provider(&self) -> Option<&str> {
        Some(self.custom_llm_provider)
    }
    fn call_type(&self) -> CallType {
        self.call_type
    }
    fn vertex_location(&self) -> Option<&str> {
        self.vertex_location
    }
    fn usage(&self) -> Usage {
        match &self.response {
            CostResponse::Completion(body) => usage_from_body(body),
            CostResponse::Video(_) => Usage::default(),
        }
    }
    // LiteLLM reads these four fields off the reply's usage map and charges the duration it names.
    fn video_usage(&self) -> Option<VideoUsageFields> {
        let CostResponse::Video(video) = &self.response else {
            return None;
        };
        let usage = video.usage.as_ref().filter(|fields| !fields.is_empty())?;
        let value = serde_json::to_value(usage).ok()?;
        let mut fields: VideoUsageFields = serde_json::from_value(value).ok()?;
        if fields.duration_seconds.is_none() {
            fields.duration_seconds = video.duration_seconds().and_then(Decimal::from_f64_retain);
        }
        Some(fields)
    }
}

impl ChargeSource for OpenAiCostRequest<'_> {
    fn kind(&self) -> ResponseKind {
        match &self.response {
            CostedResponse::Embedding(_) => ResponseKind::Embedding,
            CostedResponse::Responses(_) => ResponseKind::Responses,
        }
    }
    fn model(&self) -> &str {
        self.model
    }
    fn provider(&self) -> Option<&str> {
        Some(self.custom_llm_provider)
    }
    fn call_type(&self) -> CallType {
        self.call_type
    }
    fn usage(&self) -> Usage {
        match &self.response {
            CostedResponse::Embedding(embedding) => token_usage(&embedding.usage),
            CostedResponse::Responses(_) => Usage::default(),
        }
    }
    // A typed reply's usage converts through _transform_response_api_usage_to_chat_usage; a lax body reads the same keys.
    fn responses_usage(&self) -> Option<BillingUsage<'_>> {
        let CostedResponse::Responses(reply) = &self.response else {
            return None;
        };
        match &reply.response {
            ReplyBody::Typed(response) => response.usage.as_ref().map(BillingUsage::Response),
            ReplyBody::Lax(body) => match body.get("usage") {
                Some(Json::Object(usage)) => Some(BillingUsage::Mapping(usage)),
                Some(
                    Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
                )
                | None => None,
            },
        }
    }
}

impl ChargeSource for VertexCostRequest<'_> {
    fn model(&self) -> &str {
        self.model
    }
    fn provider(&self) -> Option<&str> {
        Some(self.custom_llm_provider.as_str())
    }
    fn vertex_location(&self) -> Option<&str> {
        self.vertex_location
    }
    fn usage(&self) -> Usage {
        let Some(usage) = self.response.usage.as_ref() else {
            return Usage::default();
        };
        token_usage(usage)
    }
}

// The usage keys LiteLLM's video branch reads, in the types the duration charge takes.
#[derive(Deserialize)]
pub(super) struct VideoUsageFields {
    duration_seconds: Option<Decimal>,
    video_resolution: Option<String>,
    provider_reported_cost_usd: Option<Decimal>,
    video_count: Option<i64>,
}
impl VideoUsageFields {
    // The borrowed view the charge carries while it prices this reply.
    pub(super) fn usage(&self) -> VideoUsage<'_> {
        VideoUsage {
            duration_seconds: self.duration_seconds,
            video_resolution: self.video_resolution.as_deref(),
            provider_reported_cost_usd: self.provider_reported_cost_usd,
            video_count: self.video_count,
        }
    }
}

// The three token counts an embedding or Vertex reply carries, read through one view.
struct TokenCounts {
    prompt: i64,
    completion: i64,
    total: i64,
}
trait UsageCounts {
    fn counts(&self) -> TokenCounts;
}
impl UsageCounts for EmbeddingUsage {
    fn counts(&self) -> TokenCounts {
        TokenCounts {
            prompt: i64::from(self.prompt_tokens),
            completion: i64::from(self.completion_tokens),
            total: i64::from(self.total_tokens),
        }
    }
}
impl UsageCounts for CostUsage {
    fn counts(&self) -> TokenCounts {
        TokenCounts {
            prompt: self.prompt_tokens,
            completion: self.completion_tokens,
            total: self.total_tokens,
        }
    }
}

// The three token counts every provider reports, in the one shape B068 reads.
fn token_usage(counts: &dyn UsageCounts) -> Usage {
    let tokens = counts.counts();
    Usage {
        prompt_tokens: tokens.prompt,
        completion_tokens: tokens.completion,
        total_tokens: tokens.total,
        prompt_tokens_details: None,
        completion_tokens_details: None,
        server_tool_use: None,
        cost: None,
        extras: IndexMap::new(),
    }
}
