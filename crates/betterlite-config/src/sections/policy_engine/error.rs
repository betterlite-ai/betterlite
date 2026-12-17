use std::str::Utf8Error;

use thiserror::Error;

use crate::loader::ConfigError;

#[derive(Debug, Error)]
pub enum PolicyEngineError {
    #[error("the policy settings are not UTF-8: {source}")]
    Utf8 {
        #[source]
        source: Utf8Error,
    },
    #[error(transparent)]
    Config {
        #[from]
        source: ConfigError,
    },
    #[error("policies.<name>.pipeline.steps must list at least 1 step, not 0")]
    NoSteps,
}
