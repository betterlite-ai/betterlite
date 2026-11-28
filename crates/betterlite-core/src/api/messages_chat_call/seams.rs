use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_models::model_capability_predicates::CapabilityPredicates;
use betterlite_prompts::arguments::json::Object;

use crate::api::messages_chat_call::ANTHROPIC_ADAPTER;
use crate::api::messages_chat_output::error::ChatOutputError;
use crate::api::messages_chat_output::output::MessageResponse;
use crate::api::messages_chat_output::records::ResponseRecord;
use crate::api::messages_chat_tools_schema::tools::ToolNameMapping;
use crate::api::messages_chat_transform::adapter::AnthropicAdapter;
use crate::api::messages_chat_transform::error::TransformError;
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_chat_transform::stream::{StreamOptions, StreamOutput};
use crate::api::messages_context_clear::result::PolyfillResult;
use crate::api::messages_stream_split::{AsyncChunkSource, ChunkSource};
use crate::api::summary_execution::completion::SummaryCompletion;

use super::records::CompletionArguments;

// The adapter call _prepare_completion_kwargs makes, behind a seam so a case can script its answer, None included
#[async_trait]
pub trait InputTranslation: Sync {
    async fn translate<Predicates>(
        &self,
        request: &mut Object,
        settings: &AdapterSettings<'_>,
        predicates: &mut Predicates,
    ) -> Result<Option<(Object, ToolNameMapping)>, TransformError>
    where
        Predicates: CapabilityPredicates + Send;
}

// B967's translator never answers None; only the is-not-a-ModelResponse branch of LiteLLM's wrapper does
#[async_trait]
impl InputTranslation for AnthropicAdapter {
    async fn translate<Predicates>(
        &self,
        request: &mut Object,
        settings: &AdapterSettings<'_>,
        predicates: &mut Predicates,
    ) -> Result<Option<(Object, ToolNameMapping)>, TransformError>
    where
        Predicates: CapabilityPredicates + Send,
    {
        self.translate_completion_input_params_with_tool_mapping(request, settings, predicates)
            .await
            .map(Some)
    }
}

// The output translation seam: Null stands for the None LiteLLM's isinstance check returns
#[derive(Clone, Copy)]
pub enum OutputTranslation {
    Adapter,
    Null,
}

impl OutputTranslation {
    pub fn translate_response(
        &self,
        response: &ResponseRecord,
        tool_name_mapping: Option<&ToolNameMapping>,
        polyfill_result: Option<&PolyfillResult>,
    ) -> Result<Option<MessageResponse>, ChatOutputError> {
        match self {
            Self::Adapter => ANTHROPIC_ADAPTER
                .translate_completion_output_params(response, tool_name_mapping, polyfill_result)
                .map(Some),
            Self::Null => Ok(None),
        }
    }

    pub fn translate_stream<S, I>(
        &self,
        source: S,
        options: StreamOptions<'_>,
        ids: I,
    ) -> Option<StreamOutput<S, I>>
    where
        S: AsyncChunkSource + ChunkSource + Send,
        I: IdSource,
    {
        match self {
            Self::Adapter => Some(
                ANTHROPIC_ADAPTER
                    .translate_completion_output_params_streaming(source, options, ids),
            ),
            Self::Null => None,
        }
    }
}

// litellm.completion and litellm.acompletion behind one port: what the call sent and what it answered
#[async_trait]
pub trait ChatCompletion: Sync {
    type Source: AsyncChunkSource + ChunkSource + Send;
    type Error: std::error::Error + Send + 'static;

    async fn complete(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<ResponseRecord, Self::Error>;

    async fn stream(&self, arguments: &CompletionArguments) -> Result<Self::Source, Self::Error>;
}
