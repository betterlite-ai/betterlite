use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::relay::comprehend_medical::ComprehendMedicalInput;
use betterlite_core::relay::cursor::CursorPassthroughInput;
use betterlite_core::relay::typesafe::TypesafePassthroughInput;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;
use rust_decimal::Decimal;

use super::super::branch::{ProviderBranch, branch_name};
use super::super::error::ProviderLogError;
use super::super::handler::{ProviderLogHandler, ProviderLogOutcome};
use super::super::input::{PassThroughResponseBody, ProviderLogInput};
use super::super::shaping::body;
use super::super::shaping::convert::{self, ChatKwargs};
use super::chat::{shape_cohere, shape_openai};
use super::direct::{shape_anthropic, shape_gemini, shape_vertex};
use super::leaves::{
    AzureSpeechArguments, DeepgramArguments, FalArguments, Leaves, TranscribeArguments,
};
use super::media::{shape_azure_speech, shape_deepgram, shape_fal_ai, shape_transcribe};
use super::relay::{shape_comprehend_medical, shape_cursor, shape_tinyfish, shape_typesafe};
use crate::pass_through_logging::anthropic_passthrough_logging::AnthropicPassthroughInput;
use crate::pass_through_logging::base_passthrough_logging::{
    PassthroughChatInput, PassthroughOutcome, UpstreamChatReply,
};
use crate::pass_through_logging::gemini_passthrough_logging::GeminiPassthroughInput;
use crate::pass_through_logging::tinyfish::billing::BlockingRun;
use crate::pass_through_logging::vertex_passthrough_handler::VertexPassthroughInput;

// One provider's dispatch over the shared leaves: the branch decides which handler input the call becomes.
pub(crate) struct Adapter {
    pub(crate) leaves: Arc<dyn Leaves>,
    pub(crate) branch: ProviderBranch,
}

// Every branch's handler, in the branch's own order; the Vertex Live branch is the one no logger serves yet.
macro_rules! shape_and_call {
    ($branch:expr, $leaves:expr, $input:ident) => {
        match $branch {
            ProviderBranch::Gemini => shape_gemini!($leaves, $input),
            ProviderBranch::Vertex => shape_vertex!($leaves, $input),
            ProviderBranch::Anthropic => shape_anthropic!($leaves, $input),
            ProviderBranch::Cohere => shape_cohere!($leaves, $input),
            ProviderBranch::OpenAi => shape_openai!($leaves, $input),
            ProviderBranch::Cursor => shape_cursor!($leaves, $input),
            ProviderBranch::ComprehendMedical => shape_comprehend_medical!($leaves, $input),
            ProviderBranch::Tinyfish => shape_tinyfish!($leaves, $input),
            ProviderBranch::AzureSpeech => shape_azure_speech!($leaves, $input),
            ProviderBranch::Transcribe => shape_transcribe!($leaves, $input),
            ProviderBranch::Typesafe => shape_typesafe!($leaves, $input),
            ProviderBranch::VertexAiLive => Err(ProviderLogError::NotBuilt {
                branch: branch_name(ProviderBranch::VertexAiLive),
            }),
            ProviderBranch::DeepgramListen => shape_deepgram!($leaves, $input),
            ProviderBranch::FalAi => shape_fal_ai!($leaves, $input),
        }
    };
}

#[async_trait]
impl ProviderLogHandler for Adapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        shape_and_call!(self.branch, self.leaves, input)
    }
}

// The body and request body both arrive as objects, and the typed kwargs carry the request body for the end-user step.
fn chat_parts(
    branch: ProviderBranch,
    response_body: Option<&PassThroughResponseBody>,
    request_body: &JsonMap,
    kwargs: &PassThroughLoggingKwargs,
) -> Result<(JsonObject, JsonObject, ChatKwargs), ProviderLogError> {
    let parsed_body = body::object_body(response_body)
        .map_err(|source| ProviderLogError::handler(branch, source))?;
    let request = body::object_from_map(request_body)
        .map_err(|source| ProviderLogError::handler(branch, source))?;
    let split = convert::split_chat_kwargs(kwargs, request.clone());
    Ok((parsed_body, request, split))
}

// The leaf returns the typed kwargs; the caller's untouched entries go back on top of its output.
fn chat_outcome(outcome: PassthroughOutcome, remainder: JsonObject) -> ProviderLogOutcome {
    ProviderLogOutcome {
        result: outcome.result,
        kwargs: convert::join_chat_kwargs(outcome.kwargs, remainder),
    }
}
