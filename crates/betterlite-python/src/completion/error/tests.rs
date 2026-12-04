#![cfg(test)]

use super::SessionError;
use crate::completion::convert::ConvertError;
use betterlite_sdk::mcp_loop::error::McpLoopSetupError;
use pyo3::Python;
use pyo3::exceptions::PyRuntimeError;

#[test]
fn session_mcp_setup_errors_are_python_runtime_errors() {
    let error = SessionError::Mcp(McpLoopSetupError::MissingUrl {
        server: String::from("search"),
    });
    let raised = pyo3::PyErr::from(error);
    Python::initialize();
    Python::attach(|py| assert!(raised.is_instance_of::<PyRuntimeError>(py)));
}

#[test]
fn malformed_session_json_stays_a_value_error() {
    let error = SessionError::Json(ConvertError::Json {
        source: serde_json::from_str::<String>("!").unwrap_err(),
    });
    let raised = pyo3::PyErr::from(error);
    Python::initialize();
    Python::attach(|py| assert!(raised.is_instance_of::<pyo3::exceptions::PyValueError>(py)));
}
