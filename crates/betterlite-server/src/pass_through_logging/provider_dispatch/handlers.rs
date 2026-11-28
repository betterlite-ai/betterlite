use std::sync::Arc;

use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::price_lookup::PriceLookup;

use super::adapters::Leaves;
use super::adapters::chat::{CohereAdapter, OpenAiAdapter};
use super::adapters::llm::{AnthropicAdapter, CursorAdapter, GeminiAdapter, VertexAdapter};
use super::adapters::media::{DeepgramAdapter, FalAiAdapter, VertexAiLiveAdapter};
use super::adapters::production::ProductionLeaves;
use super::adapters::relay::{
    AzureSpeechAdapter, ComprehendMedicalAdapter, TinyfishAdapter, TranscribeAdapter,
    TypesafeAdapter,
};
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
        let leaves: Arc<dyn Leaves> = Arc::new(ProductionLeaves::new(services));
        Self {
            gemini: Arc::new(GeminiAdapter::new(Arc::clone(&leaves))),
            vertex: Arc::new(VertexAdapter::new(Arc::clone(&leaves))),
            anthropic: Arc::new(AnthropicAdapter::new(Arc::clone(&leaves))),
            cohere: Arc::new(CohereAdapter::new(Arc::clone(&leaves))),
            openai: Arc::new(OpenAiAdapter::new(Arc::clone(&leaves))),
            cursor: Arc::new(CursorAdapter::new(Arc::clone(&leaves))),
            comprehend_medical: Arc::new(ComprehendMedicalAdapter::new(Arc::clone(&leaves))),
            tinyfish: Arc::new(TinyfishAdapter::new(Arc::clone(&leaves))),
            azure_speech: Arc::new(AzureSpeechAdapter::new(Arc::clone(&leaves))),
            transcribe: Arc::new(TranscribeAdapter::new(Arc::clone(&leaves))),
            typesafe: Arc::new(TypesafeAdapter::new(Arc::clone(&leaves))),
            vertex_ai_live: Arc::new(VertexAiLiveAdapter),
            deepgram_listen: Arc::new(DeepgramAdapter::new(Arc::clone(&leaves))),
            fal_ai: Arc::new(FalAiAdapter::new(leaves)),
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
