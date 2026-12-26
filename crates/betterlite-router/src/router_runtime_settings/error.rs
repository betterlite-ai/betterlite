use betterlite_config::loader::ConfigError;
use betterlite_config::sections::settings::JsonValue;
use thiserror::Error;

use crate::routing_timeouts::error::TimeoutError;

#[derive(Debug, Error)]
pub enum RouterSettingsError {
    #[error("router setting {key} is not an integer")]
    NotAnInteger { key: String },
    #[error("router setting retry_policy field {field} is not a valid retry count: {source}")]
    RetryPolicy {
        field: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("{name} failed: {message}")]
    Target { name: String, message: String },
}

// Why one stored router setting cannot become the value the running router reads
#[derive(Debug, Error)]
pub enum AppliedValueError {
    #[error("{value} is not a 64-bit integer")]
    NotAnInteger { value: JsonValue },
    #[error("{value} is not a number")]
    NotANumber { value: JsonValue },
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error("the value does not have the setting's shape: {0}")]
    Shape(#[from] serde_json::Error),
    #[error(transparent)]
    Config(#[from] ConfigError),
}
