use crate::call_setup::RequestMap;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::response_headers::ResponseHeaders;
use crate::completion_request::error::CompletionRequestError;
use crate::completion_request::{args::CompletionArgs, call::PreparedCall};
use crate::mcp_loop::service::McpServiceError;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_core::api::chat_agentic_loop::error::AgenticLoopError;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_plans::ChatMcpPlanError;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::mock::chat::MAX_MOCK_CHOICES;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_http::error::HttpError;
use betterlite_models::billed_tokens::BilledTokenError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::chat::{RequestError, execution::ChatError};
use betterlite_redact::secret::Redactor;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::provider_chunk_decode::wrapper::WrapperError;
use serde::de::DeserializeOwned;
use std::io::{self, Write};
use thiserror::Error;
use tokio::task::JoinError;
#[derive(Debug, Error)]
pub enum CompletionCallError {
    #[error(transparent)]
    Request(#[from] CompletionRequestError),
    #[error(transparent)]
    ChatRequest(#[from] RequestError),
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error(transparent)]
    Body(#[from] serde_json::Error),
    #[error("{message}")]
    Conversion { message: String },
    #[error(transparent)]
    Agentic(#[from] AgenticLoopError),
    #[error(transparent)]
    Mock(#[from] MockError),
    #[error("mock_response pricing failed: {0}")]
    MockPricing(#[from] BilledTokenError),
    #[error("invalid mock_response stream: {0}")]
    MockStream(#[source] ProviderChunkError),
    #[error("the {0} value is not valid here")]
    MockArgument(&'static str, #[source] serde_json::Error),
    #[error("the mock_response chunk exceeds the {0} byte limit: {1}")]
    MockChunkBytes(usize, #[source] serde_json::Error),
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    #[error(transparent)]
    Call(#[from] CallError),
    #[error(transparent)]
    McpPlan(Box<ChatMcpPlanError<McpServiceError>>),
    #[error(transparent)]
    McpLoop(Box<ChatMcpError>),
    #[error("the clock value {value} is not a representable timestamp")]
    Clock { value: i64 },
    #[error("the MCP loop task failed: {source}")]
    McpTask {
        #[source]
        source: JoinError,
    },
    #[error(
        "Palm was decommi\u{73}ioned on October 2024. Please use the `gemini/` route for Gemini Google AI Studio Models. Announcement: https://ai.google.dev/palm_docs/palm?hl=en"
    )]
    Palm,
    #[error("the MCP gateway loop is not available for this call")]
    NoMcpLoop,
    #[error("the call answered with a result of another kind: {entry}")]
    UnexpectedResult { entry: &'static str },
    #[error(
        "No response from fallbacks. Got none. Turn on `litellm.set_verbose=True` to see more details."
    )]
    NoFallbackResponse,
    #[error(
        "{last}. All fallback attempts failed. Enable verbose logging with `litellm.set_verbose=True` for details."
    )]
    AllFallbacksFailed { last: String },
    #[error("the mock call carries no mock response to answer with")]
    MissingMock,
    #[error("the model list answered nothing")]
    NoModelListAnswer,
    #[error("the request names {count} model list deployments; the maximum is {maximum}")]
    TooManyDeployments { count: usize, maximum: usize },
    #[error("the {field} value is not valid here")]
    Field { field: &'static str },
}
type CallResult<T> = Result<T, CompletionCallError>;
pub(super) fn parse_args(request: &RequestMap, limit: usize) -> CallResult<CompletionArgs> {
    let _mock = mock_input(request, limit)?;
    serde_json::from_value(serde_json::to_value(request)?).map_err(CompletionCallError::from)
}
pub(super) fn optional_kwarg<T>(call: &PreparedCall, field: &'static str) -> CallResult<Option<T>>
where
    T: DeserializeOwned,
{
    let mut value = call.kwargs.get(field);
    if let ("mock_response", Some(Json::Object(item))) = (field, value) {
        value = item.get("model_response").or(value);
    }
    let encoded = serde_json::to_value(value)?;
    serde_json::from_value(encoded)
        .map_err(|source| CompletionCallError::MockArgument(field, source))
}
pub(super) enum MockInput<'input> {
    Chunk(&'input Json),
    Response(&'input Json),
}
struct ByteLimit(usize);
impl Write for ByteLimit {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let accepted = data.len().min(self.0);
        self.0 = self.0.saturating_sub(accepted);
        Ok(accepted)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub(super) fn mock_input(request: &RequestMap, limit: usize) -> CallResult<Option<MockInput<'_>>> {
    let Some(Json::Object(fields)) = request.get("mock_response") else {
        return Ok(None);
    };
    let stream = fields.get("model_response_stream");
    let Some(chunk) = stream.or_else(|| fields.get("model_response")) else {
        return Ok(None);
    };
    if let Json::Object(data) = chunk
        && let Some(Json::List(choices)) = data.get("choices")
    {
        let count = u32::try_from(choices.len()).unwrap_or(u32::MAX);
        if count > MAX_MOCK_CHOICES {
            return Err(CompletionCallError::Mock(MockError::TooManyChoices {
                count,
                limit: MAX_MOCK_CHOICES,
            }));
        }
    }
    serde_json::to_writer(ByteLimit(limit), chunk)
        .map_err(|source| CompletionCallError::MockChunkBytes(limit, source))?;
    let tagged = stream.map_or(MockInput::Response(chunk), MockInput::Chunk);
    Ok(Some(tagged))
}
impl From<WrapperError> for CompletionCallError {
    fn from(error: WrapperError) -> Self {
        match error {
            WrapperError::Usage(source) => Self::Body(source),
            WrapperError::Chunk(source) => Self::MockStream(source),
        }
    }
}
#[must_use]
pub fn into_call_error(
    error: &CompletionCallError,
    model: &str,
    provider: &str,
    redactor: &Redactor,
) -> CallError {
    let (status, message) = if let CompletionCallError::Dispatch(source) = error {
        dispatch_parts(source)
    } else {
        (status_of(error), error.to_string())
    };
    let mut call_error = classify(model, provider, message, status, redactor);
    call_error.response_headers = provider_headers(error);
    call_error
}
// exception_type's litellm_response_headers: only a provider answer carries headers, reached directly or through the MCP loop
fn provider_headers(error: &CompletionCallError) -> Option<Box<ResponseHeaders>> {
    let chat = if let CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(chat),
    }) = error
    {
        chat
    } else if let CompletionCallError::McpLoop(source) = error
        && let ChatMcpError::Completion(chat) = source.as_ref()
    {
        chat
    } else {
        return None;
    };
    let ChatError::Provider { response } = chat else {
        return None;
    };
    Some(Box::new(ResponseHeaders::from(&response.headers)))
}
fn dispatch_parts(error: &DispatchError) -> (Option<u16>, String) {
    let status = match error {
        DispatchError::Chat { source } => return chat_parts(source),
        DispatchError::DeadlineExpired { .. } => 408,
        DispatchError::Rejected { status, .. } | DispatchError::Native { status, .. } => *status,
        DispatchError::Embedding { .. } | DispatchError::Rules { .. } => 500,
        DispatchError::MissingDeployment { .. }
        | DispatchError::NotBuilt { .. }
        | DispatchError::UnknownOperation { .. }
        | DispatchError::MismatchedOperation { .. } => 400,
    };
    (Some(status), error.to_string())
}
fn chat_parts(failure: &ChatFailure) -> (Option<u16>, String) {
    match failure {
        ChatFailure::Route(error) => (chat_status(error), error.to_string()),
        ChatFailure::Internal { message } => (Some(500), message.clone()),
        ChatFailure::InvalidControl { source } => (Some(400), source.to_string()),
        ChatFailure::Mismatched => (Some(500), failure.to_string()),
    }
}
fn chat_status(error: &ChatError) -> Option<u16> {
    match error {
        ChatError::Provider { response } => Some(response.status),
        ChatError::Timeout => Some(408),
        ChatError::MissingApiKey => Some(401),
        ChatError::UnknownModel { .. }
        | ChatError::UnknownProvider { .. }
        | ChatError::Request { .. }
        | ChatError::Streaming
        | ChatError::UnsupportedProvider { .. } => Some(400),
        ChatError::Encode { .. } | ChatError::Decode { .. } | ChatError::TooLarge => Some(500),
        ChatError::Http { .. } => None,
    }
}
const fn plan_status(error: &ChatMcpPlanError<McpServiceError>) -> Option<u16> {
    match error {
        ChatMcpPlanError::Limit(limit) => Some(limit.fields().status),
        ChatMcpPlanError::Timeout { .. } | ChatMcpPlanError::Expired(_) => Some(408),
        ChatMcpPlanError::Discovery(_) => None,
    }
}
fn status_of(error: &CompletionCallError) -> Option<u16> {
    match error {
        CompletionCallError::Request(CompletionRequestError::MockTimeout) => Some(408),
        CompletionCallError::Request(_)
        | CompletionCallError::ChatRequest(_)
        | CompletionCallError::Field { .. }
        | CompletionCallError::MockArgument(..)
        | CompletionCallError::MockPricing(_)
        | CompletionCallError::MockStream(_)
        | CompletionCallError::MockChunkBytes(..)
        | CompletionCallError::MissingMock
        | CompletionCallError::TooManyDeployments { .. }
        | CompletionCallError::NoMcpLoop => Some(400),
        CompletionCallError::NoFallbackResponse
        | CompletionCallError::AllFallbacksFailed { .. }
        | CompletionCallError::NoModelListAnswer => Some(500),
        CompletionCallError::Mock(source) => Some(source.status().unwrap_or(500)),
        CompletionCallError::McpPlan(source) => plan_status(source),
        CompletionCallError::McpLoop(source) => match source.as_ref() {
            ChatMcpError::Limit(limit) => Some(limit.fields().status),
            ChatMcpError::Timeout(_) | ChatMcpError::Execute(ExecuteError::Timeout { .. }) => {
                Some(408)
            }
            ChatMcpError::Completion(completion) => chat_status(completion),
            ChatMcpError::Execute(_)
            | ChatMcpError::Followup(_)
            | ChatMcpError::Assembly(_)
            | ChatMcpError::Record(_) => None,
        },
        CompletionCallError::Dispatch(_)
        | CompletionCallError::Palm
        | CompletionCallError::Http(_)
        | CompletionCallError::Body(_)
        | CompletionCallError::Conversion { .. }
        | CompletionCallError::Clock { .. }
        | CompletionCallError::McpTask { .. }
        | CompletionCallError::Agentic(_)
        | CompletionCallError::Resolution(_)
        | CompletionCallError::Call(_)
        | CompletionCallError::UnexpectedResult { .. } => None,
    }
}
fn classify(
    model: &str,
    provider: &str,
    message: String,
    status: Option<u16>,
    redactor: &Redactor,
) -> CallError {
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code: status,
        status_code_is_synthesized: status.is_none(),
        message: Some(message),
        body: None,
        exception_type: String::new(),
    };
    CallError::from(dispatch(&DispatchInput::Raw(Box::new(raw)), redactor))
}
