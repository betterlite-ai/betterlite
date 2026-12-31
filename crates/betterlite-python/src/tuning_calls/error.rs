use std::collections::BTreeMap;

use betterlite_config::loader::ConfigError;
use betterlite_env::EnvError;
use betterlite_http::error::HttpError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_provider::api::fine_tuning_dispatch::error::FineTuningDispatchError;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyRuntimeError};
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

impl Raised {
    pub(crate) fn into_pyerr(self) -> PyErr {
        match self {
            Self::Failure(failure) => match serde_json::to_string(&failure) {
                Ok(text) => NativeTuningError::new_err(text),
                Err(_encoding) => PyRuntimeError::new_err(failure.message),
            },
            Self::Python(error) => *error,
        }
    }
}
