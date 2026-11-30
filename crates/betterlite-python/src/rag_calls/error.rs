use super::convert::NativeRagErrorPayload;
use crate::completion::error::SessionError as CompletionSessionError;
use crate::cost::settings::SettingsError;
use crate::rerank::error::SessionError as RerankSessionError;
use crate::vector_search::error::SessionError as SearchSessionError;
use betterlite_bedrock::credentials::chain::ChainError;
use betterlite_config::loader::ConfigError;
use betterlite_config::tls::TlsPolicyError;
use betterlite_env::EnvError;
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::pool::PoolError;
use betterlite_redact::error::RedactionError;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError, PyValueError};
create_exception!(betterlite_native, NativeRagError, PyException);
// NativeRagError carries the payload main.py maps to LiteLLM's exception class.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn class_error(class: &ErrorClass) -> PyErr {
    let payload = NativeRagErrorPayload::from_class(class);
    match serde_json::to_string(&payload) {
        Ok(text) => NativeRagError::new_err(text),
        Err(_encoding) => PyRuntimeError::new_err(payload.message),
    }
}
// Every failure building a session: each wrapped error keeps its own type and message.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildFailure {
    #[error(transparent)]
    Completion(#[from] CompletionSessionError),
    #[error(transparent)]
    Search(#[from] SearchSessionError),
    #[error(transparent)]
    Rerank(#[from] RerankSessionError),
    #[error(transparent)]
    Redactor(#[from] RedactionError),
    #[error(transparent)]
    Tls(#[from] TlsPolicyError),
    #[error(transparent)]
    Proxy(#[from] EnvError),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Chain(#[from] ChainError),
    #[error("the {what} settings could not be read: {source}")]
    Config {
        what: &'static str,
        // boxed to keep the error under result_large_err's 128-byte limit
        #[source]
        source: Box<ConfigError>,
    },
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("the session text is not JSON of the expected shape: {0}")]
    Json(#[from] serde_json::Error),
}
impl From<BuildFailure> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: BuildFailure) -> Self {
        let message = error.to_string();
        if let BuildFailure::Json(_) = &error {
            return PyValueError::new_err(message);
        }
        PyRuntimeError::new_err(message)
    }
}
