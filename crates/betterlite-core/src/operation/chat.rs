use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::control_options::{ControlOptions, InvalidControlOption};
use betterlite_openai::chat::ChatRequest as ClientChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_openai::stream::SseError;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError,
};
use betterlite_openai::text_completion_transport::sdk::SdkError;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use thiserror::Error;

pub mod first_message;

pub struct ChatRequest {
    pub call_id: String,
    pub model_id: String,
    pub request: Box<ClientChatRequest>,
    // the typed message cannot tell an absent content key from a null one, so the caller reads it from the body
    pub first_message_has_content: bool,
    pub calls: Arc<dyn ChatCall>,
    // the route's pre-call LoggingState, shared so a provider failure posts on it; None where no route state exists
    pub logging: Option<Arc<Mutex<LoggingState>>>,
}

// the existing chat implementation sits behind this seam, so the pipeline stays in betterlite-core
#[async_trait]
pub trait ChatCall: Send + Sync {
    fn prepare(&self, request: &ClientChatRequest) -> Result<ControlOptions, ChatFailure>;
    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure>;
    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure>;

    // the text-completion deployment a chat request may land on, per main.py's dispatch
    fn endpoint(&self, _deployment: &ChatDeployment) -> ChatEndpoint {
        ChatEndpoint::Chat
    }

    async fn text(
        &self,
        _call: ChatCallInput<'_>,
        _mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        Err(no_text_endpoint())
    }
}

fn no_text_endpoint() -> ChatFailure {
    ChatFailure::Internal {
        message: String::from("this chat port has no text completion endpoint"),
    }
}

pub struct ChatCallInput<'call> {
    pub deployment: ChatDeployment,
    pub request: &'call ClientChatRequest,
    pub logging: Option<&'call Mutex<LoggingState>>,
}

// the completion body as the provider framework writes it, so core never names a provider crate type
pub struct ChatCompletionAnswer {
    pub body: Vec<u8>,
    pub upstream_headers: HeaderMap,
    pub upstream_time: Duration,
}

pub struct ChatStreamAnswer {
    pub body: BoxStream<'static, Result<Vec<u8>, StreamReadError>>,
    pub upstream_headers: HeaderMap,
    pub upstream_time: Duration,
}

pub enum ChatResult {
    Completion(ChatCompletionAnswer),
    Stream(ChatStreamAnswer),
}

pub enum TextCallMode {
    Buffered { convert: bool },
    Streamed,
}

#[derive(Debug, Error)]
pub enum ChatFailure {
    #[error(transparent)]
    Route(#[from] ChatError),
    #[error("{message}")]
    Internal { message: String },
    #[error(transparent)]
    InvalidControl {
        #[from]
        source: InvalidControlOption,
    },
    #[error("the provider answered a different operation than the one sent")]
    Mismatched,
}

// handler.py wraps a text stream's failure in OpenAIError with the SDK error's status, None when it had none; a broken read or a read timeout keeps its transport cause
#[must_use]
pub fn text_failure(error: TextCompletionError) -> StreamReadError {
    let status = match error.status {
        ErrorStatus::Code(status) => Some(status),
        ErrorStatus::Missing | ErrorStatus::Null => None,
    };
    if let ErrorSource::Serialize(source) = *error.source {
        return StreamReadError::Encode(source);
    }
    if let ErrorSource::Sdk(sdk) = *error.source
        && let SdkError::Sse(read) = *sdk
    {
        match read {
            SseError::Body(source) => return StreamReadError::Transport(source),
            SseError::Timeout(_) => return StreamReadError::Transport(HttpError::Timeout),
            SseError::TooLarge => {}
        }
    }
    let failure = ProviderFailure {
        status,
        error_type: WireField::MISSING,
        param: WireField::MISSING,
        message: error.message,
        mapping: FailureMapping::Raw,
    };
    StreamReadError::Provider(Box::new(failure))
}

mod tests;
