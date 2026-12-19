use async_trait::async_trait;
use betterlite_core::cost::image_dispatch::options::OptionalParams;
use betterlite_core::relay::comprehend_medical::ComprehendMedicalInput;
use betterlite_core::relay::cursor::CursorPassthroughInput;
use betterlite_core::relay::typesafe::TypesafePassthroughInput;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::HeaderMap;
use rust_decimal::Decimal;

use super::super::error::ProviderLogError;
use super::super::handler::ProviderLogOutcome;
use crate::pass_through_logging::anthropic_passthrough_logging::AnthropicPassthroughInput;
use crate::pass_through_logging::base_passthrough_logging::{
    PassthroughChatInput, PassthroughOutcome,
};
use crate::pass_through_logging::gemini_passthrough_logging::GeminiPassthroughInput;
use crate::pass_through_logging::tinyfish::billing::BlockingRun;
use crate::pass_through_logging::vertex_ai_live_logging::VertexAiLiveInput;
use crate::pass_through_logging::vertex_passthrough_handler::VertexPassthroughInput;

pub(crate) type LeafResult = Result<ProviderLogOutcome, ProviderLogError>;
pub(crate) type ChatResult = Result<PassthroughOutcome, ProviderLogError>;

pub(crate) struct AzureSpeechArguments<'input> {
    pub logging_obj: &'input StreamLoggingObject,
    pub url_route: &'input str,
    pub response_body: &'input [u8],
    pub request_body: Option<&'input [u8]>,
    pub result: &'input str,
    pub kwargs: &'input PassThroughLoggingKwargs,
}
pub(crate) struct TranscribeArguments<'input> {
    pub logging_obj: &'input StreamLoggingObject,
    pub url_route: &'input str,
    pub result: &'input str,
    pub start_time: DateTime<FixedOffset>,
    pub end_time: DateTime<FixedOffset>,
    pub cache_hit: bool,
    pub request_headers: &'input HeaderMap,
    pub request_body: &'input JsonMap,
    pub response_cost: Decimal,
    pub kwargs: PassThroughLoggingKwargs,
}
pub(crate) struct DeepgramArguments<'input> {
    pub logging_obj: &'input StreamLoggingObject,
    pub upstream_url: &'input str,
    pub messages: &'input [Json],
    pub kwargs: &'input PassThroughLoggingKwargs,
}
pub(crate) struct FalArguments<'input> {
    pub logging_obj: &'input StreamLoggingObject,
    pub url_route: &'input str,
    pub response_body: &'input Json,
    pub request_body: &'input OptionalParams,
    pub kwargs: &'input PassThroughLoggingKwargs,
}

// The leaf handlers the adapters call, behind one seam so a test can stand in for every provider at its input.
#[async_trait]
pub(crate) trait Leaves: Send + Sync {
    fn gemini(&self, input: GeminiPassthroughInput<'_>) -> LeafResult;
    fn vertex(&self, input: VertexPassthroughInput<'_>) -> LeafResult;
    fn anthropic(
        &self,
        input: AnthropicPassthroughInput<'_>,
        call_log: &mut LoggingState,
    ) -> LeafResult;
    fn cohere(&self, input: PassthroughChatInput<'_>) -> ChatResult;
    fn openai(&self, input: PassthroughChatInput<'_>) -> ChatResult;
    fn cursor(&self, input: CursorPassthroughInput<'_>) -> LeafResult;
    fn comprehend_medical(&self, input: ComprehendMedicalInput<'_>) -> LeafResult;
    fn tinyfish(&self, input: BlockingRun<'_>) -> LeafResult;
    fn azure_speech(&self, arguments: AzureSpeechArguments<'_>) -> LeafResult;
    fn transcribe(&self, arguments: TranscribeArguments<'_>) -> LeafResult;
    fn typesafe(&self, input: &TypesafePassthroughInput<'_>) -> LeafResult;
    fn vertex_ai_live(&self, input: VertexAiLiveInput<'_>) -> LeafResult;
    async fn deepgram_listen(&self, arguments: DeepgramArguments<'_>) -> LeafResult;
    fn fal_ai(&self, arguments: FalArguments<'_>) -> LeafResult;
}
