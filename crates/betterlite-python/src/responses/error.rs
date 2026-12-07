use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_core::api::responses_create_call::error::AsyncCreateError;
use betterlite_logging::logging_state::LoggingStateError;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};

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
    #[error("the responses session could not be built: {message}")]
    Setup { message: String },
}

impl From<SessionError> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: SessionError) -> Self {
        match &error {
            SessionError::Json { .. } => PyValueError::new_err(error.to_string()),
            SessionError::Setup { .. } => PyRuntimeError::new_err(error.to_string()),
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
    #[error("the responses stream could not be built: {message}")]
    Synthetic { message: String },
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

impl Failure {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn payload(&self, redactor: &Redactor) -> ErrorPayload {
        match self {
            Failure::Create(error) => ErrorPayload::from_create(
                &error.sdk_failure(redactor),
                &error.provider,
                &error.model,
            ),
            Failure::Convert(error) => {
                ErrorPayload::from_message("ValueError", error.to_string(), 400, "", "")
            }
            Failure::Logging(error) => {
                ErrorPayload::from_message("APIConnectionError", error.to_string(), 500, "", "")
            }
            Failure::Rewrite(error) => {
                ErrorPayload::from_message("APIError", error.to_string(), 500, "", "")
            }
            Failure::Redaction(error) => {
                ErrorPayload::from_message("APIError", error.to_string(), 500, "", "")
            }
            Failure::Synthetic { message } => {
                ErrorPayload::from_message("APIError", message.clone(), 500, "", "")
            }
            Failure::Encode { source } => {
                ErrorPayload::from_message("APIError", source.to_string(), 500, "", "")
            }
            Failure::Gateway { message } => {
                ErrorPayload::from_message("ValueError", message.clone(), 400, "", "")
            }
            Failure::Answer => ErrorPayload::from_message(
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
