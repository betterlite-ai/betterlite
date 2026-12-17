use betterlite_config::loader::ConfigError;
use thiserror::Error;

use crate::pillar_runtime::error::PillarRuntimeError;

#[derive(Debug, Error)]
pub enum PillarBuildError {
    #[error(transparent)]
    Settings(#[from] Box<ConfigError>),
    #[error(transparent)]
    Runtime(#[from] Box<PillarRuntimeError>),
}

impl PillarBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        // MissingSecrets is a plain exception, outside the startup handler's ValueError catch.
        match self {
            Self::Settings(_) => true,
            Self::Runtime(error) => match **error {
                PillarRuntimeError::MissingApiKey => false,
                PillarRuntimeError::Timeout(_) => true,
            },
        }
    }
}
