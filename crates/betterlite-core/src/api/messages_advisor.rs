use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::messages_fake_stream::MessagesFakeStream;
use super::messages_native_execute::entry::MessagesEntryResult;
use super::messages_native_execute::error::MessagesExecuteError;
use super::messages_native_execute::seams::InterceptorRequest;

pub mod context;
pub mod credentials;
mod error;
pub mod handler;
pub mod settings;
pub mod sub_call;
mod tests;
pub mod tool;
mod wire;

// The named arguments anthropic_messages forwards to the interceptor, plus the caller's extras.
pub struct MessagesAdvisorInput<'request> {
    pub model: &'request str,
    pub messages: &'request [Json],
    pub tools: Option<&'request [Json]>,
    pub stream: bool,
    pub max_tokens: i64,
    pub custom_llm_provider: Option<&'request str>,
    pub api_key: Option<&'request SecretString>,
    pub api_base: Option<&'request str>,
    pub metadata: Option<&'request Json>,
    pub stop_sequences: Option<&'request Json>,
    pub system: Option<&'request Json>,
    pub temperature: Option<&'request Json>,
    pub thinking: Option<&'request Json>,
    pub tool_choice: Option<&'request Json>,
    pub top_k: Option<&'request Json>,
    pub top_p: Option<&'request Json>,
    pub kwargs: &'request IndexMap<String, Json>,
}

impl<'borrow, 'request: 'borrow> From<&'borrow InterceptorRequest<'request>>
    for MessagesAdvisorInput<'borrow>
{
    fn from(request: &'borrow InterceptorRequest<'request>) -> Self {
        Self {
            model: request.model,
            messages: request.messages,
            tools: request.tools,
            stream: request.stream,
            max_tokens: request.max_tokens,
            custom_llm_provider: request.custom_llm_provider,
            api_key: request.api_key,
            api_base: request.api_base,
            metadata: request.metadata,
            stop_sequences: request.stop_sequences,
            system: request.system,
            temperature: request.temperature,
            thinking: request.thinking,
            tool_choice: request.tool_choice,
            top_k: request.top_k,
            top_p: request.top_p,
            kwargs: request.kwargs,
        }
    }
}

// handle's answer: the final response, or that same response as the caller's fake SSE stream.
pub enum MessagesAdvisorResult {
    Response(Json),
    Stream(Json),
}

impl MessagesAdvisorResult {
    pub fn into_entry(self) -> Result<MessagesEntryResult, MessagesExecuteError> {
        match self {
            Self::Response(value) => Ok(MessagesEntryResult::Response(value)),
            Self::Stream(value) => {
                let frames = MessagesFakeStream::new(&value)?;
                Ok(MessagesEntryResult::Stream(Box::new(frames)))
            }
        }
    }
}
