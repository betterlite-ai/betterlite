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
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::price_lookup::PriceLookup;

use super::super::branch::ProviderBranch;
use super::super::deepgram::DeepgramListenLogger;
use super::super::error::ProviderLogError;
use super::super::handler::ProviderLogOutcome;
use super::super::handlers::ProviderLogServices;
use super::super::vertex::VertexPassthroughLeaf;
use super::leaves::{
    AzureSpeechArguments, DeepgramArguments, FalArguments, Leaves, TranscribeArguments,
};
use crate::media_relay_logging::fal::fal_ai_passthrough_handler;
use crate::pass_through_logging::anthropic_passthrough_logging::{
    AnthropicPassthroughInput, AnthropicPassthroughLogger,
};
use crate::pass_through_logging::base_passthrough_logging::{
    PassthroughChatInput, PassthroughOutcome,
};
use crate::pass_through_logging::cohere_passthrough_logging::CoherePassthroughLogger;
use crate::pass_through_logging::gemini_passthrough_logging::{
    GeminiPassthroughInput, GeminiPassthroughLogger,
};
use crate::pass_through_logging::openai_passthrough_logging::OpenAiPassthroughLogger;
use crate::pass_through_logging::tinyfish::billing::{BlockingRun, TinyfishRunBilling};
use crate::pass_through_logging::transcribe_logging::{
    TranscribeHandlerInput, transcribe_passthrough_handler,
};
use crate::pass_through_logging::vertex_passthrough_handler::VertexPassthroughInput;

// The leaves a served proxy logs through, with the three stateless loggers built from the services once.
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
    payload_builder: Arc<dyn StandardPayloadBuilder>,
    catalog: Arc<ModelCatalog>,
    azure_lookup: Arc<dyn PriceLookup + Send + Sync>,
    deepgram: Arc<dyn DeepgramListenLogger>,
    fal_lookup: Arc<dyn PriceLookup + Send + Sync>,
    fal_queue_base: Option<String>,
}

impl ProductionLeaves {
    pub(crate) fn new(services: ProviderLogServices) -> Self {
        let ProviderLogServices {
            gemini,
            vertex,
            anthropic,
            cohere_chat,
            cohere_embedding,
            openai,
            tinyfish,
            payload_builder,
            catalog,
            azure_lookup,
            deepgram,
            fal_lookup,
            fal_queue_base,
        } = services;
        let cohere = CoherePassthroughLogger::new(cohere_chat, cohere_embedding);
        let cursor = CursorPassthroughLogger::new(Arc::clone(&payload_builder));
        let comprehend_medical = ComprehendMedicalLogger::new(Arc::clone(&payload_builder));
        let typesafe =
            TypesafePassthroughLogger::new(Arc::clone(&payload_builder), Arc::clone(&catalog));
        Self {
            gemini,
            vertex,
            anthropic,
            cohere,
            openai,
            cursor,
            comprehend_medical,
            tinyfish,
            typesafe,
            payload_builder,
            catalog,
            azure_lookup,
            deepgram,
            fal_lookup,
            fal_queue_base,
        }
    }
}

#[async_trait]
impl Leaves for ProductionLeaves {
    fn gemini(
        &self,
        input: GeminiPassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.gemini
            .gemini_passthrough_handler(input)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Gemini, source))
    }

    fn vertex(
        &self,
        input: VertexPassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.vertex
            .vertex_passthrough_handler(input)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Vertex, source))
    }

    fn anthropic(
        &self,
        input: AnthropicPassthroughInput<'_>,
        call_log: &mut LoggingState,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        self.anthropic
            .anthropic_passthrough_handler(input, call_log)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Anthropic, source))
    }

    fn cohere(
        &self,
        input: PassthroughChatInput<'_>,
    ) -> Result<PassthroughOutcome, ProviderLogError> {
        self.cohere
            .cohere_passthrough_handler(input)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Cohere, source))
    }

    fn openai(
        &self,
        input: PassthroughChatInput<'_>,
    ) -> Result<PassthroughOutcome, ProviderLogError> {
        self.openai
            .openai_passthrough_handler(input)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::OpenAi, source))
    }

    fn cursor(
        &self,
        input: CursorPassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        Ok(ProviderLogOutcome::from(
            self.cursor.cursor_passthrough_handler(input),
        ))
    }

    fn comprehend_medical(
        &self,
        input: ComprehendMedicalInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        Ok(ProviderLogOutcome::from(
            self.comprehend_medical.comprehend_medical_handler(input),
        ))
    }

    fn tinyfish(&self, input: BlockingRun<'_>) -> Result<ProviderLogOutcome, ProviderLogError> {
        Ok(ProviderLogOutcome::from(
            self.tinyfish.tinyfish_passthrough_handler(input),
        ))
    }

    fn azure_speech(
        &self,
        arguments: AzureSpeechArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let request = AzureSpeechPassthroughRequest {
            logging_obj: arguments.logging_obj,
            url_route: arguments.url_route,
            response_body: arguments.response_body,
            request_body: arguments.request_body,
            result: arguments.result,
            kwargs: arguments.kwargs,
            lookup: self.azure_lookup.as_ref(),
        };
        Ok(ProviderLogOutcome::from(azure_speech_handler(&request)))
    }

    fn transcribe(
        &self,
        arguments: TranscribeArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let input = TranscribeHandlerInput {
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
        };
        Ok(ProviderLogOutcome::from(transcribe_passthrough_handler(
            input,
        )))
    }

    fn typesafe(
        &self,
        input: &TypesafePassthroughInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        Ok(ProviderLogOutcome::from(
            self.typesafe.typesafe_passthrough_handler(input),
        ))
    }

    async fn deepgram_listen(
        &self,
        arguments: DeepgramArguments<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let request = DeepgramListenRequest {
            upstream_url: arguments.upstream_url,
            messages: arguments.messages,
            kwargs: arguments.kwargs,
            catalog: self.catalog.as_ref(),
        };
        DeepgramListenLogger::listen_outcome(
            self.deepgram.as_ref(),
            arguments.logging_obj,
            &request,
        )
        .await
    }

    fn fal_ai(&self, arguments: FalArguments<'_>) -> Result<ProviderLogOutcome, ProviderLogError> {
        let request = FalPassthroughRequest {
            url_route: arguments.url_route,
            response_body: arguments.response_body,
            request_body: arguments.request_body,
            kwargs: arguments.kwargs,
            lookup: self.fal_lookup.as_ref(),
            queue_base: self.fal_queue_base.as_deref(),
        };
        fal_ai_passthrough_handler(arguments.logging_obj, &request)
            .map(ProviderLogOutcome::from)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))
    }
}
