use pyo3::PyErr;
use pyo3::exceptions::PyRuntimeError;

use crate::completion::error::NativeError;

use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};

// A native text that did not convert is a ValueError; only a serialization failure is a plain Exception.
impl From<ConvertError> for PyErr {
    #[cfg_attr(test, mutants::skip)]
    fn from(error: ConvertError) -> Self {
        let kind = match &error {
            ConvertError::Json { .. }
            | ConvertError::Field { .. }
            | ConvertError::UnknownSetting(_)
            | ConvertError::Strategy(_)
            | ConvertError::Fallback(_)
            | ConvertError::Config(_)
            | ConvertError::RetryPolicy(_) => VALUE_ERROR,
            ConvertError::Encode { .. } => "Exception",
        };
        native(NativeErrorPayload::plain(kind, error.to_string()))
    }
}

// The JSON payload every native error carries; a serialization failure falls back to a runtime error.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn native(payload: NativeErrorPayload) -> PyErr {
    match serde_json::to_string(&payload) {
        Ok(text) => NativeError::new_err(text),
        Err(_encoding) => PyRuntimeError::new_err(payload.message),
    }
}
