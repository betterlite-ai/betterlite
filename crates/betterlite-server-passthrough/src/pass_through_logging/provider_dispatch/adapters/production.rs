use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::media_relay_logging::deepgram::DeepgramListenRequest;
use betterlite_core::api::media_relay_logging::fal::FalPassthroughRequest;
use betterlite_core::api::passthrough_logging::azure_speech::{
    AzureSpeechPassthroughRequest, azure_speech_handler,
};
use betterlite_core::relay::comprehend_medical::{ComprehendMedicalInput, ComprehendMedicalLogger};
use betterlite_core::relay::cursor::{CursorPassthroughInput, CursorPassthroughLogger};
use betterlite_core::relay::typesafe::{TypesafePassthroughInput, TypesafePassthroughLogger};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::source::CatalogStore;

use super::super::branch::ProviderBranch;
use super::super::deepgram::DeepgramListenLogger;
use super::super::error::ProviderLogError;
use super::super::handler::ProviderLogOutcome;
use super::super::handlers::ProviderLogServices;
use super::super::vertex::VertexPassthroughLeaf;
use super::leaves::{
    AzureSpeechArguments, ChatResult, DeepgramArguments, FalArguments, LeafResult, Leaves,
    TranscribeArguments,
};
use crate::media_relay_logging::fal::fal_ai_passthrough_handler;
use crate::pass_through_logging::anthropic_passthrough_logging::{
    AnthropicPassthroughInput, AnthropicPassthroughLogger,
};
use crate::pass_through_logging::base_passthrough_logging::PassthroughChatInput;
use crate::pass_through_logging::cohere_passthrough_logging::CoherePassthroughLogger;
use crate::pass_through_logging::gemini_passthrough_logging::{
    GeminiPassthroughInput, GeminiPassthroughLogger,
};
use crate::pass_through_logging::openai_passthrough_logging::OpenAiPassthroughLogger;
use crate::pass_through_logging::tinyfish::billing::{BlockingRun, TinyfishRunBilling};
use crate::pass_through_logging::transcribe_logging::{
    TranscribeHandlerInput, transcribe_passthrough_handler,
};
use crate::pass_through_logging::vertex_ai_live_logging::{VertexAiLiveInput, VertexAiLiveLogger};
use crate::pass_through_logging::vertex_passthrough_handler::VertexPassthroughInput;

pub(crate) struct ProductionLeaves {
    gemini: Arc<GeminiPassthroughLogger>,
    vertex: Arc<dyn VertexPassthroughLeaf>,
    anthropic: Arc<AnthropicPassthroughLogger>,
    cohere: CoherePassthroughLogger,
    openai: Arc<OpenAiPassthroughLogger>,
    cursor: CursorPassthroughLogger,
    comprehend_medical: ComprehendMedicalLogger,
    tinyfish: Arc<TinyfishRunBilling>,
    typesafe: TypesafePassthroughLogger,
    vertex_ai_live: Arc<VertexAiLiveLogger>,
    payload_builder: Arc<dyn StandardPayloadBuilder>,
    model_cost: Arc<CatalogStore>,
    azure_lookup: Arc<dyn PriceLookup + Send + Sync>,
    deepgram: Arc<dyn DeepgramListenLogger>,
    fal: Arc<dyn PriceLookup + Send + Sync>,
    queue_base: Option<String>,
}

impl ProductionLeaves {
    pub(crate) fn from_services(services: ProviderLogServices) -> Arc<dyn Leaves> {
        let cohere = CoherePassthroughLogger::new(
            services.cohere_chat,
            Arc::clone(&services.cohere_embedding),
        );
        let cursor = CursorPassthroughLogger::new(Arc::clone(&services.payload_builder));
        let comprehend_medical =
            ComprehendMedicalLogger::new(Arc::clone(&services.payload_builder));
        let typesafe = TypesafePassthroughLogger::new(
            Arc::clone(&services.payload_builder),
            Arc::clone(&services.model_cost),
        );
        Arc::new(Self {
            gemini: services.gemini,
            vertex: services.vertex,
            anthropic: services.anthropic,
            cohere,
            openai: services.openai,
            cursor,
            comprehend_medical,
            tinyfish: services.tinyfish,
            typesafe,
            vertex_ai_live: services.vertex_ai_live,
            payload_builder: services.payload_builder,
            model_cost: services.model_cost,
            azure_lookup: services.azure_lookup,
            deepgram: services.deepgram,
            fal: services.fal_lookup,
            queue_base: services.fal_queue_base,
        })
    }
}

#[async_trait]
impl Leaves for ProductionLeaves {
    fn gemini(&self, input: GeminiPassthroughInput<'_>) -> LeafResult {
        self.gemini
            .gemini_passthrough_handler(input)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Gemini, source))
    }
    fn vertex(&self, input: VertexPassthroughInput<'_>) -> LeafResult {
        self.vertex
            .vertex_passthrough_handler(input)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Vertex, source))
    }
    fn anthropic(
        &self,
        input: AnthropicPassthroughInput<'_>,
        call_log: &mut LoggingState,
    ) -> LeafResult {
        self.anthropic
            .anthropic_passthrough_handler(input, call_log)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Anthropic, source))
    }
    fn cohere(&self, input: PassthroughChatInput<'_>) -> ChatResult {
        self.cohere
            .cohere_passthrough_handler(input)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Cohere, source))
    }
    fn openai(&self, input: PassthroughChatInput<'_>) -> ChatResult {
        self.openai
            .openai_passthrough_handler(input)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::OpenAi, source))
    }
    fn cursor(&self, input: CursorPassthroughInput<'_>) -> LeafResult {
        Ok(ProviderLogOutcome::from(
            self.cursor.cursor_passthrough_handler(input),
        ))
    }
    fn comprehend_medical(&self, input: ComprehendMedicalInput<'_>) -> LeafResult {
        Ok(ProviderLogOutcome::from(
            self.comprehend_medical.comprehend_medical_handler(input),
        ))
    }
    fn tinyfish(&self, input: BlockingRun<'_>) -> LeafResult {
        Ok(ProviderLogOutcome::from(
            self.tinyfish.tinyfish_passthrough_handler(input),
        ))
    }
    fn azure_speech(&self, arguments: AzureSpeechArguments<'_>) -> LeafResult {
        let lookup = self.azure_lookup.as_ref();
        let request = AzureSpeechPassthroughRequest {
            logging_obj: arguments.logging_obj,
            url_route: arguments.url_route,
            response_body: arguments.response_body,
            request_body: arguments.request_body,
            result: arguments.result,
            kwargs: arguments.kwargs,
            lookup,
        };
        Ok(ProviderLogOutcome::from(azure_speech_handler(&request)))
    }
    fn transcribe(&self, arguments: TranscribeArguments<'_>) -> LeafResult {
        Ok(ProviderLogOutcome::from(transcribe_passthrough_handler(
            TranscribeHandlerInput {
                logging_obj: arguments.logging_obj,
                url_route: arguments.url_route,
                result: arguments.result,
                start_time: arguments.start_time,
                end_time: arguments.end_time,
                cache_hit: arguments.cache_hit,
                request_headers: arguments.request_headers,
                request_body: arguments.request_body,
                response_cost: arguments.response_cost,
                kwargs: arguments.kwargs,
                payload_builder: self.payload_builder.as_ref(),
            },
        )))
    }
    fn typesafe(&self, input: &TypesafePassthroughInput<'_>) -> LeafResult {
        Ok(ProviderLogOutcome::from(
            self.typesafe.typesafe_passthrough_handler(input),
        ))
    }
    fn vertex_ai_live(&self, input: VertexAiLiveInput<'_>) -> LeafResult {
        Ok(ProviderLogOutcome::from(
            self.vertex_ai_live
                .vertex_ai_live_passthrough_handler(input),
        ))
    }
    async fn deepgram_listen(&self, arguments: DeepgramArguments<'_>) -> LeafResult {
        let snapshot = self.model_cost.load();
        let request = DeepgramListenRequest {
            upstream_url: arguments.upstream_url,
            messages: arguments.messages,
            kwargs: arguments.kwargs,
            catalog: snapshot.catalog.as_ref(),
        };
        self.deepgram
            .listen_outcome(arguments.logging_obj, &request)
            .await
    }
    fn fal_ai(&self, arguments: FalArguments<'_>) -> LeafResult {
        let request = FalPassthroughRequest {
            url_route: arguments.url_route,
            response_body: arguments.response_body,
            request_body: arguments.request_body,
            kwargs: arguments.kwargs,
            lookup: self.fal.as_ref(),
            queue_base: self.queue_base.as_deref(),
        };
        fal_ai_passthrough_handler(arguments.logging_obj, &request)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))
    }
}
