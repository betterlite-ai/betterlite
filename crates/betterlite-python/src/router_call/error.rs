use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::RouterError;
use pyo3::PyErr;
use pyo3::exceptions::PyRuntimeError;

use crate::completion::error::NativeError;

use super::convert::{ConvertError, NativeErrorPayload, VALUE_ERROR};

// A native text that did not convert is a ValueError; only a serialization failure is a plain Exception.
pub(crate) fn convert_error(error: ConvertError) -> PyErr {
    let kind = match &error {
        ConvertError::Json { .. }
        | ConvertError::Field { .. }
        | ConvertError::UnknownSetting(_)
        | ConvertError::Settings(_) => VALUE_ERROR,
        ConvertError::Encode { .. } => "Exception",
    };
    native(NativeErrorPayload::plain(kind, error.to_string()))
}

pub(crate) fn router_error(error: RouterError) -> PyErr {
    native(NativeErrorPayload::from_router_error(&error))
}

pub(crate) fn generic_error(error: GenericError) -> PyErr {
    native(NativeErrorPayload::from_generic_error(&error))
}

// A router that could not be built is an environment failure, not a caller mistake.
pub(crate) fn runtime_error(error: &dyn std::fmt::Display) -> PyErr {
    PyRuntimeError::new_err(error.to_string())
}

pub(crate) fn plain(kind: &str, message: String) -> PyErr {
    native(NativeErrorPayload::plain(kind, message))
}

fn native(payload: NativeErrorPayload) -> PyErr {
    match serde_json::to_string(&payload) {
        Ok(text) => NativeError::new_err(text),
        Err(_encoding) => PyRuntimeError::new_err(payload.message),
    }
}
