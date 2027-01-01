use betterlite_config::loader::ConfigError;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_core::api::response_synthetic_events::error::SyntheticEventsError;
use betterlite_core::api::responses_create::error::RoundError;
use betterlite_core::api::responses_create_call::error::AsyncCreateError;
use betterlite_core::api::responses_mcp_dispatch::interception::SessionFailure;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::mcp_loop::error::McpLoopSetupError;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};

use crate::completion::error::SessionError as CompletionSessionError;
use crate::vector_search::error::SessionError as SearchSessionError;

use super::convert::{ConvertError, ErrorPayload};

create_exception!(betterlite_native, NativeResponsesError, PyException);

// One responses session could not be built from its settings text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("the settings are not a JSON object: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("the subscription settings could not be loaded: {0}")]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Completion(#[from] CompletionSessionError),
    #[error(transparent)]
    Mcp(#[from] McpLoopSetupError),
    #[error(transparent)]
    Search(#[from] SearchSessionError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
}

impl From<SessionError> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: SessionError) -> Self {
        match &error {
            SessionError::Json { .. } => PyValueError::new_err(error.to_string()),
            SessionError::Config(_)
            | SessionError::Completion(_)
            | SessionError::Mcp(_)
            | SessionError::Search(_)
            | SessionError::Redaction(_) => PyRuntimeError::new_err(error.to_string()),
        }
    }
}

// Everything a native call or its stream can fail with, before it becomes the exception Python raises.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Failure {
    #[error(transparent)]
    Create(#[from] AsyncCreateError),
    #[error(transparent)]
    Convert(#[from] ConvertError),
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Redaction(#[from] RedactionError),
    #[error("the responses stream could not be built: {source}")]
    Synthetic {
        #[from]
        source: SyntheticEventsError,
    },
    #[error("the responses answer is not valid JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the gateway create call is malformed: {message}")]
    Gateway { message: String },
    #[error("the responses call answered something that is not a Responses response")]
    Answer,
}

impl From<Failure> for RoundError {
    fn from(error: Failure) -> Self {
        Self::Session(match error {
            Failure::Create(source) => SessionFailure::Create(source),
            Failure::Convert(ConvertError::Json { source }) => SessionFailure::Payload(source),
            Failure::Convert(ConvertError::Request { message }) => SessionFailure::Request(message),
            Failure::Logging(source) => SessionFailure::Logging(source),
            Failure::Rewrite(source) => SessionFailure::Rewrite(source),
            Failure::Redaction(source) => SessionFailure::Redaction(source),
            Failure::Synthetic { source } => SessionFailure::Synthetic(source),
            Failure::Encode { source } => SessionFailure::Encode(source),
            Failure::Gateway { message } => SessionFailure::Gateway(message),
            Failure::Answer => SessionFailure::Answer,
        })
    }
}

impl Failure {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn payload(&self, redactor: &Redactor) -> ErrorPayload {
        match self {
            Self::Create(error) => ErrorPayload::from_create(
                &error.sdk_failure(redactor),
                &error.provider,
                &error.model,
            ),
            Self::Convert(error) => {
                ErrorPayload::from_message("ValueError", error.to_string(), 400, "", "")
            }
            Self::Logging(error) => {
                ErrorPayload::from_message("APIConnectionError", error.to_string(), 500, "", "")
            }
            Self::Rewrite(error) => {
                ErrorPayload::from_message("APIError", error.to_string(), 500, "", "")
            }
            Self::Redaction(error) => {
                ErrorPayload::from_message("APIError", error.to_string(), 500, "", "")
            }
            Self::Synthetic { source } => {
                ErrorPayload::from_message("APIError", source.to_string(), 500, "", "")
            }
            Self::Encode { source } => {
                ErrorPayload::from_message("APIError", source.to_string(), 500, "", "")
            }
            Self::Gateway { message } => {
                ErrorPayload::from_message("ValueError", message.clone(), 400, "", "")
            }
            Self::Answer => ErrorPayload::from_message(
                "APIError",
                String::from(
                    "the responses call answered something that is not a Responses response",
                ),
                500,
                "",
                "",
            ),
        }
    }
}

// The JSON text a NativeResponsesError carries: the exception class and the fields its Python constructor keeps.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn native_error(failure: &Failure, redactor: &Redactor) -> PyErr {
    match serde_json::to_string(&failure.payload(redactor)) {
        Ok(text) => NativeResponsesError::new_err(text),
        Err(error) => PyRuntimeError::new_err(error.to_string()),
    }
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn stream_error(payload: &ErrorPayload) -> PyErr {
    match serde_json::to_string(payload) {
        Ok(text) => NativeResponsesError::new_err(text),
        Err(error) => PyRuntimeError::new_err(error.to_string()),
    }
}
