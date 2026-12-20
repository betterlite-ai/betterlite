use betterlite_core::api::realtime_backend_transport::error::ClientCloseError;
use betterlite_core::api::realtime_contracts::error::WebSocketError;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

#[cfg_attr(test, mutants::skip)]
pub(super) fn socket_error(error: &PyErr) -> WebSocketError {
    WebSocketError {
        message: error.to_string(),
    }
}

// LiteLLM tells a RuntimeError apart from every other close failure, because only a completed or already-closing socket is safe to ignore
#[cfg_attr(test, mutants::skip)]
pub(super) fn close_error(error: &PyErr) -> ClientCloseError {
    let message = error.to_string();
    if Python::attach(|py| error.is_instance_of::<PyRuntimeError>(py)) {
        ClientCloseError::Runtime { message }
    } else {
        ClientCloseError::Other { message }
    }
}
