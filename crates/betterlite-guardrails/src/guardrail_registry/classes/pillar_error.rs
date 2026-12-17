use betterlite_config::loader::ConfigError;
use thiserror::Error;

use crate::pillar_runtime::error::PillarRuntimeError;

#[derive(Debug, Error)]
pub enum PillarBuildError {
    #[error(transparent)]
    Settings(#[from] Box<ConfigError>),
    #[error(transparent)]
    Runtime(#[from] PillarRuntimeError),
}

impl PillarBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        // MissingSecrets is a plain exception, outside the startup handler's ValueError catch.
        match self {
            Self::Runtime(PillarRuntimeError::MissingApiKey) => false,
            Self::Settings(_) | Self::Runtime(PillarRuntimeError::Timeout(_)) => true,
        }
    }
}
