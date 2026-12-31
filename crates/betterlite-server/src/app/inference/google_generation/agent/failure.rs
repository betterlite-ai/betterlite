use betterlite_core::api::genai::chat_call::ChatCallError;
use betterlite_core::api::genai::generate_content::error::{
    GenerateContentError, GenerateContentFailure,
};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_provider::a2a_chat::error::{A2aError, A2aFailure};
use betterlite_redact::secret::Redactor;
use betterlite_vertex::genai::session::error::GenaiConfigError;
use thiserror::Error;

const PROVIDER: &str = "a2a";
// one of the phrases exception_type reads as litellm.Timeout
const TIMED_OUT: &str = "Request timed out";

#[derive(Debug, Error)]
pub(crate) enum A2aCallError {
    #[error(transparent)]
    Config(#[from] A2aFailure),
    #[error(transparent)]
    Reply(#[from] A2aError),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("the A2A agent url does not parse: {0}")]
    Url(#[from] url::ParseError),
    #[error("the A2A agent headers are not HTTP headers: {0}")]
    Headers(#[from] http::Error),
    #[error("the A2A call data does not convert: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the blocking A2A completion is not served on the proxy")]
    Blocking,
}

// exception_type over an A2AError keeps the agent's status and a timed-out call reads as litellm.Timeout; a local failure stays the session's ValueError
pub(crate) fn a2a_class(
    failure: GenerateContentFailure<GenaiConfigError, A2aCallError>,
    model: &str,
    redactor: &Redactor,
) -> ErrorClass {
    let GenerateContentError::Adapter(ChatCallError::Completion { source, .. }) = &failure.error
    else {
        return failure.class;
    };
    let (message, status_code) = match source {
        A2aCallError::Reply(error) => (error.message.clone(), Some(error.status_code)),
        A2aCallError::Transport(
            TransportError::ConnectTimeout(_) | TransportError::Deadline(_),
        ) => (TIMED_OUT.to_owned(), None),
        A2aCallError::Transport(error) => (error.to_string(), None),
        A2aCallError::Config(_)
        | A2aCallError::Url(_)
        | A2aCallError::Headers(_)
        | A2aCallError::Json(_)
        | A2aCallError::Blocking => return failure.class,
    };
    let raw = RawException {
        model: model.to_owned(),
        custom_llm_provider: PROVIDER.to_owned(),
        error_str: message.clone(),
        status_code,
        status_code_is_synthesized: false,
        message: Some(message),
        body: None,
        exception_type: "A2AError".to_owned(),
    };
    dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
}
