use super::super::rates::usage_from_body;
use crate::pass_through_logging::gemini_passthrough_logging::cost::{CostRequest, CostResponse};
use crate::pass_through_logging::response_costing::ResponseCostRequest;
use betterlite_core::cost::usage::ResponseKind;
use betterlite_core::openai_pricing::CompletionCostRequest as OpenAiCostRequest;
use betterlite_core::openai_pricing::CostedResponse;
use betterlite_core::routes::CallType;
use betterlite_logging::fields::usage::Usage;
use betterlite_models::cost_usage::CostUsage;
use betterlite_openai::embedding::EmbeddingUsage;
use betterlite_vertex::vertex_relay_metadata::types::CompletionCostRequest as VertexCostRequest;
use indexmap::IndexMap;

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
