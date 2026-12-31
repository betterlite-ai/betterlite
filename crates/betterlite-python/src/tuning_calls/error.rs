use std::collections::BTreeMap;

use betterlite_config::loader::ConfigError;
use betterlite_env::EnvError;
use betterlite_http::error::HttpError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_provider::api::fine_tuning_dispatch::error::{
    FineTuningDispatchError, WireResponse,
};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError};
use pyo3::types::{PyAnyMethods as _, PyBytes, PyDict};
use pyo3::{PyErr, PyResult, Python};
use serde::Serialize;

create_exception!(betterlite_native, NativeTuningError, PyException);

// The JSON text NativeTuningError carries: the LiteLLM exception name and the fields its class keeps.
#[derive(Debug, Serialize)]
pub(crate) struct Failure {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) body: Option<Json>,
    #[serde(skip)]
    pub(crate) wire: Option<Box<WireResponse>>,
    pub(crate) headers: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) response_headers: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sdk_body: Option<Extra>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WireError {
    #[error("the proxy environment could not be read: {source}")]
    Proxy {
        #[source]
        source: EnvError,
    },
    #[error("the fine-tuning settings could not be read: {source}")]
    Config {
        #[source]
        source: ConfigError,
    },
    #[error("the outbound http client could not be built: {source}")]
    Client {
        #[source]
        source: HttpError,
    },
    #[error(transparent)]
    Dispatch(#[from] FineTuningDispatchError),
}

// What a native method raises: a LiteLLM exception described as JSON, or a plain Python error.
#[derive(Debug)]
pub(crate) enum Raised {
    Failure(Box<Failure>),
    Python(Box<PyErr>),
}

// The shared builder consumes sdk_body as response content. Restore the actual wire bytes separately.
fn provider_exception(py: Python<'_>, text: String, wire: &WireResponse) -> PyResult<PyErr> {
    let errors = py.import("betterlite._completion.errors")?;
    let payload = errors
        .getattr("ERROR_PAYLOAD")?
        .call_method1("validate_json", (&text,))?;
    // Only the SDK extracts exception attributes such as param from a response dictionary.
    let body = payload.call_method1("pop", ("body",))?;
    let error = errors.call_method1("_build_error", (&payload,))?;
    if !payload.contains("sdk_body")? {
        // A raw SDK envelope can contain a scalar or null error instead of a dictionary.
        if body.is_instance_of::<PyDict>() && payload.get_item("llm_provider")?.is_none() {
            error.setattr("body", body.get_item("error")?)?;
        } else {
            error.setattr("body", body)?;
        }
        error.setattr("type", py.None())?;
        error.setattr("code", py.None())?;
        error.setattr("param", py.None())?;
    }
    let status = payload.get_item("status_code")?;
    error.setattr("status_code", &status)?;
    let request = errors.call_method1("Request", (wire.method.as_str(), &wire.url))?;
    error.setattr("request", &request)?;
    let headers = payload.get_item("response_headers")?;
    let response = errors.call_method1(
        "Response",
        (status, request, headers, PyBytes::new(py, &wire.bytes)),
    )?;
    error.setattr("response", response)?;
    let exception = PyErr::from_value(error);
    exception.set_cause(py, Some(NativeTuningError::new_err(text)));
    Ok(exception)
}

impl Raised {
    pub(crate) fn into_pyerr(self) -> PyErr {
        let failure = match self {
            Self::Failure(failure) => failure,
            Self::Python(error) => return *error,
        };
        let Ok(text) = serde_json::to_string(&failure) else {
            return PyRuntimeError::new_err(failure.message);
        };
        let Some(wire) = failure.wire else {
            return NativeTuningError::new_err(text);
        };
        Python::attach(|py| match provider_exception(py, text, &wire) {
            Ok(exception) | Err(exception) => exception,
        })
    }
}
