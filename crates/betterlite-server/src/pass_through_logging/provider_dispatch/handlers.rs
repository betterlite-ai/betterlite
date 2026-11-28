use std::sync::Arc;

use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::price_lookup::PriceLookup;

use super::adapters::call::Adapter;
use super::adapters::production::ProductionLeaves;
use super::branch::ProviderBranch;
use super::deepgram::DeepgramListenLogger;
use super::handler::ProviderLogHandler;
use super::vertex::VertexPassthroughLeaf;
use crate::pass_through_logging::anthropic_passthrough_logging::AnthropicPassthroughLogger;
use crate::pass_through_logging::base_passthrough_logging::PassthroughChatLogger;
use crate::pass_through_logging::cohere_passthrough_logging::CohereEmbeddingTools;
use crate::pass_through_logging::gemini_passthrough_logging::GeminiPassthroughLogger;
use crate::pass_through_logging::openai_passthrough_logging::OpenAiPassthroughLogger;
use crate::pass_through_logging::tinyfish::billing::TinyfishRunBilling;

// One branch's handler over the shared leaves; the leaves expression is a reference to the Arc holding them.
macro_rules! handler_for {
    ($leaves:expr, $branch:ident) => {
        Arc::new(Adapter {
            leaves: Arc::clone($leaves),
            branch: ProviderBranch::$branch,
        })
    };
}

pub(crate) use handler_for;

// The collaborators B8931 builds once and hands to ProviderLogHandlers::production.
pub struct ProviderLogServices {
    pub gemini: Arc<GeminiPassthroughLogger>,
    pub vertex: Arc<dyn VertexPassthroughLeaf>,
    pub anthropic: Arc<AnthropicPassthroughLogger>,
    pub cohere_chat: PassthroughChatLogger,
    pub cohere_embedding: Arc<dyn CohereEmbeddingTools>,
    pub openai: Arc<OpenAiPassthroughLogger>,
    pub tinyfish: Arc<TinyfishRunBilling>,
    pub payload_builder: Arc<dyn StandardPayloadBuilder>,
    pub catalog: Arc<ModelCatalog>,
    pub azure_lookup: Arc<dyn PriceLookup + Send + Sync>,
    pub deepgram: Arc<dyn DeepgramListenLogger>,
    pub fal_lookup: Arc<dyn PriceLookup + Send + Sync>,
    // The configured FAL_AI_QUEUE_API_BASE; absent means the public queue host.
    pub fal_queue_base: Option<String>,
}

// One handler per ProviderBranch variant, in the branch's own order.
pub struct ProviderLogHandlers {
    pub gemini: Arc<dyn ProviderLogHandler>,
    pub vertex: Arc<dyn ProviderLogHandler>,
    pub anthropic: Arc<dyn ProviderLogHandler>,
    pub cohere: Arc<dyn ProviderLogHandler>,
    pub openai: Arc<dyn ProviderLogHandler>,
    pub cursor: Arc<dyn ProviderLogHandler>,
    pub comprehend_medical: Arc<dyn ProviderLogHandler>,
    pub tinyfish: Arc<dyn ProviderLogHandler>,
    pub azure_speech: Arc<dyn ProviderLogHandler>,
    pub transcribe: Arc<dyn ProviderLogHandler>,
    pub typesafe: Arc<dyn ProviderLogHandler>,
    pub vertex_ai_live: Arc<dyn ProviderLogHandler>,
    pub deepgram_listen: Arc<dyn ProviderLogHandler>,
    pub fal_ai: Arc<dyn ProviderLogHandler>,
}

impl ProviderLogHandlers {
    // The adapters over the real leaves; B8931 builds the services once per process.
    #[must_use]
    pub fn production(services: ProviderLogServices) -> Self {
        let leaves = ProductionLeaves::new(services);
        Self {
            gemini: handler_for!(&leaves, Gemini),
            vertex: handler_for!(&leaves, Vertex),
            anthropic: handler_for!(&leaves, Anthropic),
            cohere: handler_for!(&leaves, Cohere),
            openai: handler_for!(&leaves, OpenAi),
            cursor: handler_for!(&leaves, Cursor),
            comprehend_medical: handler_for!(&leaves, ComprehendMedical),
            tinyfish: handler_for!(&leaves, Tinyfish),
            azure_speech: handler_for!(&leaves, AzureSpeech),
            transcribe: handler_for!(&leaves, Transcribe),
            typesafe: handler_for!(&leaves, Typesafe),
            vertex_ai_live: handler_for!(&leaves, VertexAiLive),
            deepgram_listen: handler_for!(&leaves, DeepgramListen),
            fal_ai: handler_for!(&leaves, FalAi),
        }
    }

    pub(crate) fn handler(&self, branch: ProviderBranch) -> Arc<dyn ProviderLogHandler> {
        match branch {
            ProviderBranch::Gemini => Arc::clone(&self.gemini),
            ProviderBranch::Vertex => Arc::clone(&self.vertex),
            ProviderBranch::Anthropic => Arc::clone(&self.anthropic),
            ProviderBranch::Cohere => Arc::clone(&self.cohere),
            ProviderBranch::OpenAi => Arc::clone(&self.openai),
            ProviderBranch::Cursor => Arc::clone(&self.cursor),
            ProviderBranch::ComprehendMedical => Arc::clone(&self.comprehend_medical),
            ProviderBranch::Tinyfish => Arc::clone(&self.tinyfish),
            ProviderBranch::AzureSpeech => Arc::clone(&self.azure_speech),
            ProviderBranch::Transcribe => Arc::clone(&self.transcribe),
            ProviderBranch::Typesafe => Arc::clone(&self.typesafe),
            ProviderBranch::VertexAiLive => Arc::clone(&self.vertex_ai_live),
            ProviderBranch::DeepgramListen => Arc::clone(&self.deepgram_listen),
            ProviderBranch::FalAi => Arc::clone(&self.fal_ai),
        }
    }
}
