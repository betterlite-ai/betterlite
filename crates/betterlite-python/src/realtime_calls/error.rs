use std::collections::BTreeMap;

use betterlite_bedrock::credentials::chain::ChainError;
use betterlite_config::api::realtime_http_calls::SettingsError;
use betterlite_config::loader::ConfigError;
use betterlite_config::tls::TlsPolicyError;
use betterlite_env::EnvError;
use betterlite_error::normalize::NormalizeError;
use betterlite_http::error::HttpError;
use betterlite_logging::logging_metadata::base64::Base64Error;
use betterlite_logging::worker::WorkerError;
use betterlite_redact::error::RedactionError;
use pyo3::PyErr;
use pyo3::create_exception;
use pyo3::exceptions::PyException;
use serde::Serialize;
use thiserror::Error;

use crate::cost::settings::SettingsError as CostSettingsError;

create_exception!(betterlite_native, NativeRealtimeError, PyException);

// One failure as main.py's raise_native_error reads it: the class name and the fields that class takes
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct CallFailure {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) status_code: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) headers: Option<BTreeMap<String, String>>,
}

impl CallFailure {
    pub(crate) fn class(kind: &str, message: String) -> Self {
        Self {
            kind: kind.to_owned(),
            message,
            status_code: None,
            headers: None,
        }
    }

    pub(crate) fn exception(&self) -> PyErr {
        match serde_json::to_string(self) {
            Ok(payload) => NativeRealtimeError::new_err(payload),
            Err(_error) => NativeRealtimeError::new_err(self.message.clone()),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum SessionError {
    #[error("the realtime session settings are not JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("the realtime HTTP settings are invalid: {0}")]
    HttpSettings(#[source] SettingsError),
    #[error("the redactor could not be built: {0}")]
    Redact(#[source] RedactionError),
    #[error("the proxy environment could not be read: {0}")]
    Proxy(#[source] EnvError),
    #[error("the TLS policy could not be resolved: {0}")]
    Tls(#[source] TlsPolicyError),
    #[error("the outbound http client could not be built: {0}")]
    Client(#[source] HttpError),
    #[error("the AWS credential chain could not be built: {0}")]
    AwsCredentials(#[source] ChainError),
    #[error("the realtime settings are invalid: {0}")]
    Connection(#[source] ConfigError),
    #[error("the realtime config is invalid: {0}")]
    Config(#[source] ConfigError),
    #[error("the failure normalizer could not be built: {0}")]
    Normalizer(#[source] NormalizeError),
    #[error("the logging truncator could not be built: {0}")]
    Truncator(#[source] Base64Error),
    #[error("the logging worker could not be started: {0}")]
    Worker(#[source] WorkerError),
    #[error("the realtime cost settings are invalid: {0}")]
    Cost(#[source] CostSettingsError),
    #[error("the registered callbacks could not be read: {0}")]
    Callbacks(#[source] PyErr),
}
