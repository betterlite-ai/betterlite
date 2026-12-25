use betterlite_config::loader::ConfigError;
use betterlite_context::anthropic_catalog_lookup::error::CatalogLookupError;
use betterlite_redact::error::RedactionError;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};

use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;

use crate::completion::error::SessionError as CompletionSessionError;

use super::convert::ErrorPayload;

create_exception!(betterlite_native, NativeMessagesError, PyException);

// One messages session could not be built from its settings text.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("the settings are not a JSON object: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Client(#[from] CompletionSessionError),
    #[error("the anthropic credentials could not be read: {0}")]
    Credentials(#[from] ConfigError),
    #[error("the anthropic candidate patterns could not be read: {0}")]
    Patterns(#[from] CatalogLookupError),
    #[error("the redactor could not be built: {0}")]
    Redaction(#[from] RedactionError),
}

impl From<SessionError> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: SessionError) -> Self {
        match &error {
            SessionError::Json(_) => PyValueError::new_err(error.to_string()),
            SessionError::Client(_)
            | SessionError::Credentials(_)
            | SessionError::Patterns(_)
            | SessionError::Redaction(_) => PyRuntimeError::new_err(error.to_string()),
        }
    }
}

// The JSON text a NativeMessagesError carries: the exception class and the fields its Python constructor keeps.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn native_error(failure: &MessagesFailure) -> PyErr {
    let payload = ErrorPayload::from_failure(failure);
    match serde_json::to_string(&payload) {
        Ok(text) => NativeMessagesError::new_err(text),
        Err(_encoding) => PyRuntimeError::new_err(failure.message.clone()),
    }
}
