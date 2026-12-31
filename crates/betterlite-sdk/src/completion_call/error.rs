use crate::call_wrapper::error::CallError;
use crate::call_wrapper::response_headers::ResponseHeaders;
use crate::completion_request::error::CompletionRequestError;
use crate::mcp_loop::service::McpServiceError;
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_core::api::chat_agentic_loop::error::AgenticLoopError;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_plans::ChatMcpPlanError;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::dispatch::{
    RawException, RawExceptionBody, dispatch_answered, is_openai_family,
};
use betterlite_http::error::{HttpError, StreamReadError};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::billed_tokens::BilledTokenError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::chat::{RequestError, execution::ChatError};
use betterlite_redact::secret::Redactor;
use betterlite_streaming::provider_chunk_decode::wrapper::WrapperError;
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
    Stream(#[from] StreamReadError),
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
    MockStream(#[from] WrapperError),
    #[error("the {0} value is not valid here")]
    MockArgument(&'static str, #[source] serde_json::Error),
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
    let response = provider_response(error);
    // only an openai SDK error holds the answer's body and text; other families raise without them
    let sdk_response = response.filter(|_| is_openai_family(provider));
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code: status,
        status_code_is_synthesized: status.is_none(),
        message: Some(message),
        body: sdk_response.and_then(|answer| provider_body(&answer.body)),
        exception_type: String::new(),
    };
    // exception_type() classifies an openai SDK error on its message, which holds the provider's whole answer
    let text = sdk_response.and_then(|answer| std::str::from_utf8(&answer.body).ok());
    let class = dispatch_answered(&raw, text, redactor);
    let mut call_error = CallError::from(class);
    // exception_type's litellm_response_headers
    call_error.response_headers =
        response.map(|answer| Box::new(ResponseHeaders::from(&answer.headers)));
    call_error.sent_body = sdk_response
        .and_then(|answer| sent_body(&answer.body))
        .map(Box::new);
    call_error
}
// openai's _make_status_error: the error object of a JSON mapping, the whole decoded body without one, and the answer's text when it is no JSON
#[must_use]
pub fn sent_body(bytes: &[u8]) -> Option<Json> {
    let text = std::str::from_utf8(bytes).ok()?;
    Some(match serde_json::from_str(text) {
        Ok(Json::Object(mut fields)) => fields
            .shift_remove("error")
            .unwrap_or_else(|| Json::Object(fields)),
        Ok(other) => other,
        Err(_) => Json::Text(text.trim().to_owned()),
    })
}
// the openai SDK's e.body: the error object, or the whole body without one
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ProviderBody {
    Wrapped { error: RawExceptionBody },
    Flat(RawExceptionBody),
}
// the type, param and code openai.APIError reads off the body; the body's message stays out, so the class message stays the one dispatch builds
#[must_use]
pub fn provider_body(bytes: &[u8]) -> Option<RawExceptionBody> {
    let (ProviderBody::Wrapped { error: body } | ProviderBody::Flat(body)) =
        serde_json::from_slice(bytes).ok()?;
    Some(RawExceptionBody {
        kind: body.kind,
        param: body.param,
        code: body.code,
        message: None,
        error: None,
    })
}
// only a provider answer carries a status body and headers, reached directly or through the MCP loop
fn provider_response(error: &CompletionCallError) -> Option<&UpstreamResponse> {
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
    Some(response.as_ref())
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
        CompletionCallError::Stream(stream) => stream.status(),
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
