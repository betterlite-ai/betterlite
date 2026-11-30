use super::convert::NativeRagErrorPayload;
use betterlite_error::error::ErrorClass;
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
// Every failure building a session: the sub-session builders keep their own errors private.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildFailure {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Cost(#[from] super::cost::BuildError),
    #[error(transparent)]
    Embedder(#[from] super::embedder::EmbedderError),
    #[error("the session text is not JSON of the expected shape: {0}")]
    Json(#[from] serde_json::Error),
}
impl From<BuildFailure> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: BuildFailure) -> Self {
        let message = error.to_string();
        match error {
            BuildFailure::Json(_) => PyValueError::new_err(message),
            BuildFailure::Message(_) | BuildFailure::Cost(_) | BuildFailure::Embedder(_) => {
                PyRuntimeError::new_err(message)
            }
        }
    }
}
