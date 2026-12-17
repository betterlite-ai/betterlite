use thiserror::Error;

use crate::loader::ConfigError;

#[derive(Debug, Error)]
pub enum PolicyEngineError {
    #[error(transparent)]
    Config {
        #[from]
        source: ConfigError,
    },
    #[error("policies.<name>.pipeline.steps must list at least 1 step, not 0")]
    NoSteps,
}
