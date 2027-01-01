use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use betterlite_http::proxy::limits::body_text::body_text;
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
use serde::Deserialize;
use serde_with::{As, DefaultOnError};
use thiserror::Error;

use crate::api::chat_mcp_loop::error::ChatMcpError;
use crate::api::responses_mcp_execute::error::ExecuteError;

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
    let (kind, param, code) = match *error.source {
        ErrorSource::Serialize(source) => return StreamReadError::Encode(source),
        ErrorSource::Sdk(sdk) => match *sdk {
            SdkError::Sse(SseError::Body(source)) => return StreamReadError::Transport(source),
            SdkError::Sse(SseError::Timeout(source)) => return StreamReadError::Timeout(source),
            SdkError::Status(details) => (details.error_type, details.param, details.code),
            SdkError::Sse(SseError::TooLarge) | SdkError::Decode(_) | SdkError::Other { .. } => {
                (None, None, None)
            }
        },
        ErrorSource::Transform(_)
        | ErrorSource::Logging(_)
        | ErrorSource::Chunk(_)
        | ErrorSource::Raised
        | ErrorSource::Invalid { .. } => (None, None, None),
    };
    let failure = ProviderFailure {
        status,
        code,
        error_type: kind.map_or(WireField::MISSING, WireField::Text),
        param: param.map_or(WireField::MISSING, WireField::Text),
        message: error.message,
        mapping: FailureMapping::Raw,
    };
    StreamReadError::Provider(Box::new(failure))
}

#[derive(Deserialize)]
struct RefusalFields {
    #[serde(rename = "type")]
    kind: Option<String>,
    param: Option<String>,
    #[serde(default, deserialize_with = "As::<DefaultOnError>::deserialize")]
    code: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Refusal {
    Nested { error: RefusalFields },
    Message { error: String },
    Flat(RefusalFields),
    Text(String),
}

// The HTTP status wins even when the provider includes a different or symbolic code.
#[must_use]
pub fn provider_refusal(status: u16, headers: &HeaderMap, body: &[u8]) -> ProviderFailure {
    let decoded = body_text(headers, body).unwrap_or_default();
    let (kind, param, code, message) = match serde_json::from_str(&decoded) {
        Ok(Refusal::Nested { error: fields } | Refusal::Flat(fields)) => {
            (fields.kind, fields.param, fields.code, fields.message)
        }
        Ok(Refusal::Message { error: text } | Refusal::Text(text)) => {
            (None, None, None, Some(text))
        }
        Err(_) => (None, None, None, Some(decoded)),
    };
    ProviderFailure {
        status: Some(status),
        code,
        error_type: kind.map_or(WireField::Null, WireField::Text),
        param: param.map_or(WireField::Null, WireField::Text),
        message: message.unwrap_or_default(),
        mapping: FailureMapping::Raw,
    }
}

impl From<ChatMcpError> for StreamReadError {
    fn from(error: ChatMcpError) -> Self {
        match error {
            ChatMcpError::Completion(ChatError::Provider { response }) => {
                let info = provider_refusal(response.status, &response.headers, &response.body);
                Self::Provider(Box::new(info))
            }
            ChatMcpError::Completion(ChatError::Http { source }) => Self::Connection(source),
            ChatMcpError::Timeout(source)
            | ChatMcpError::Execute(ExecuteError::Timeout { source }) => Self::Timeout(source),
            ChatMcpError::Completion(ChatError::Timeout) => Self::Transport(HttpError::Timeout),
            ChatMcpError::Completion(ChatError::Encode { source })
            | ChatMcpError::Record(source) => Self::Encode(source),
            ChatMcpError::Completion(
                ChatError::UnknownModel { .. }
                | ChatError::UnknownProvider { .. }
                | ChatError::Request { .. }
                | ChatError::Streaming
                | ChatError::UnsupportedProvider { .. }
                | ChatError::MissingApiKey
                | ChatError::Decode { .. }
                | ChatError::TooLarge,
            )
            | ChatMcpError::Execute(
                ExecuteError::Limit(_)
                | ExecuteError::Selection(_)
                | ExecuteError::Metadata { .. }
                | ExecuteError::Principal(_)
                | ExecuteError::ArgumentType
                | ExecuteError::UnofferedTool
                | ExecuteError::Pii { .. }
                | ExecuteError::Guardrail { .. }
                | ExecuteError::Http { .. }
                | ExecuteError::Transport { .. }
                | ExecuteError::Logging,
            )
            | ChatMcpError::Followup(_)
            | ChatMcpError::Assembly(_)
            | ChatMcpError::Limit(_) => Self::Local(io::Error::other(error)),
        }
    }
}

mod tests;
