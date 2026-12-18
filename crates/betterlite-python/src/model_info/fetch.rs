use betterlite_core::model_catalog_fetch::FetchError;
use http::HeaderMap;
use pyo3::PyErr;
use pyo3::exceptions::PyValueError;

use super::error::ModelInfoError;

pub(crate) use betterlite_core::model_catalog_fetch::header_pairs;

// Keeps the moved header pair helper reachable under this module's previous path.
const _: fn(&HeaderMap) -> Vec<(String, String)> = header_pairs;

// Runtime::new builds the HTTP client before parsing the bundled map, so Python sees one error type for both.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RuntimeInitError {
    #[error(transparent)]
    ModelInfo(#[from] ModelInfoError),
    #[error(transparent)]
    Fetch(FetchError),
}

impl From<FetchError> for RuntimeInitError {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::Proxy { source } => Self::ModelInfo(ModelInfoError::Proxy { source }),
            FetchError::Client { source } => Self::ModelInfo(ModelInfoError::Client { source }),
            FetchError::InvalidUrl(source) => Self::Fetch(FetchError::InvalidUrl(source)),
            FetchError::Transport(source) => Self::Fetch(FetchError::Transport(source)),
            FetchError::HeaderName(source) => Self::Fetch(FetchError::HeaderName(source)),
            FetchError::HeaderValue(source) => Self::Fetch(FetchError::HeaderValue(source)),
            FetchError::Blocking => Self::Fetch(FetchError::Blocking),
        }
    }
}

impl From<RuntimeInitError> for PyErr {
    fn from(error: RuntimeInitError) -> Self {
        match error {
            RuntimeInitError::ModelInfo(source) => PyErr::from(source),
            RuntimeInitError::Fetch(source) => PyValueError::new_err(source.to_string()),
        }
    }
}
