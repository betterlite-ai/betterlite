use std::error::Error;

use thiserror::Error;

use crate::api::messages_chat_output::error::ChatOutputError;
use crate::api::messages_chat_prepare::prepare::PrepareError;
use crate::api::messages_chat_transform::error::TransformError;
use crate::api::messages_reasoning_route::seams::ReasoningRouteError;

// _prepare_completion_kwargs' own refusals: the translator's failure, its null answer, and the reasoning policy's.
#[derive(Debug, Error)]
pub enum ArgumentsError {
    #[error(transparent)]
    Translation(#[from] TransformError),
    #[error("Failed to translate request to OpenAI format")]
    RequestTranslation,
    #[error(transparent)]
    Reasoning(#[from] ReasoningRouteError),
    #[error("the {field} value is not a finite number")]
    Unrepresentable { field: &'static str },
}

// One handler call: the wrapper's or the completion's failure, the adapter's typed refusal, and the two null ValueErrors.
#[derive(Debug, Error)]
pub enum MessagesChatCallError<CompletionError>
where
    CompletionError: Error + 'static,
{
    #[error(transparent)]
    Arguments(#[from] ArgumentsError),
    #[error(transparent)]
    Preparation(#[from] PrepareError),
    #[error(transparent)]
    Completion(CompletionError),
    #[error(transparent)]
    Output(#[from] ChatOutputError),
    #[error("Failed to transform streaming response")]
    StreamTranslation,
    #[error("Failed to transform response to Anthropic format")]
    ResponseTranslation,
}
