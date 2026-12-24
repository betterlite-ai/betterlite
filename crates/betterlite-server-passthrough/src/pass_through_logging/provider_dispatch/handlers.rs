use std::sync::Arc;

use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::source::CatalogStore;

use super::adapters::Leaves;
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
use crate::pass_through_logging::vertex_ai_live_logging::VertexAiLiveLogger;

pub struct ProviderLogServices {
    pub gemini: Arc<GeminiPassthroughLogger>,
    pub vertex: Arc<dyn VertexPassthroughLeaf>,
    pub anthropic: Arc<AnthropicPassthroughLogger>,
    pub cohere_chat: PassthroughChatLogger,
    pub cohere_embedding: Arc<dyn CohereEmbeddingTools>,
    pub openai: Arc<OpenAiPassthroughLogger>,
    pub tinyfish: Arc<TinyfishRunBilling>,
    pub vertex_ai_live: Arc<VertexAiLiveLogger>,
    pub payload_builder: Arc<dyn StandardPayloadBuilder>,
    // the one live cost map; each call loads it once
    pub model_cost: Arc<CatalogStore>,
    pub azure_lookup: Arc<dyn PriceLookup + Send + Sync>,
    pub deepgram: Arc<dyn DeepgramListenLogger>,
    pub fal_lookup: Arc<dyn PriceLookup + Send + Sync>,
    // The configured FAL_AI_QUEUE_API_BASE; absent means the public queue host.
    pub fal_queue_base: Option<String>,
}

// One handler per ProviderBranch variant, in the branch's own order, over one shared leaves table.
macro_rules! handler_table {
    ($($field:ident: $branch:ident),+ $(,)?) => {
        pub struct ProviderLogHandlers {
            $(pub $field: Arc<dyn ProviderLogHandler>,)+
        }
        impl ProviderLogHandlers {
            // The adapters over the real leaves; B8931 builds the services once per process.
            #[must_use]
            pub fn production(services: ProviderLogServices) -> Self {
                let leaves = ProductionLeaves::from_services(services);
                Self::over(&leaves)
            }
            // The adapters over whatever leaves the caller supplies; tests pass a recorder.
            pub(crate) fn over(leaves: &Arc<dyn Leaves>) -> Self {
                Self {
                    $($field: Arc::new(Adapter {
                        leaves: Arc::clone(leaves),
                        branch: ProviderBranch::$branch,
                    }),)+
                }
            }
            pub(crate) fn handler(&self, branch: ProviderBranch) -> Arc<dyn ProviderLogHandler> {
                match branch {
                    $(ProviderBranch::$branch => Arc::clone(&self.$field),)+
                }
            }
        }
    };
}

handler_table! {
    gemini: Gemini, vertex: Vertex, anthropic: Anthropic, cohere: Cohere,
    openai: OpenAi, cursor: Cursor, comprehend_medical: ComprehendMedical,
    tinyfish: Tinyfish, azure_speech: AzureSpeech, transcribe: Transcribe,
    typesafe: Typesafe, vertex_ai_live: VertexAiLive,
    deepgram_listen: DeepgramListen, fal_ai: FalAi,
}
