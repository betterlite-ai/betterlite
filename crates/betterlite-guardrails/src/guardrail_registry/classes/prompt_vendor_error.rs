use std::time::TryFromFloatSecsError;

use thiserror::Error;

use crate::aim::error::AimError;
use crate::aporia_guardrail::error::AporiaGuardrailError;
use crate::cato::error::CatoError;
use crate::dynamoai::error::DynamoAiError;
use crate::enkryptai::error::EnkryptAiError;
use crate::javelin::error::JavelinInitializationError;

// one wrapper variant per error a held prompt vendor constructor can return
#[derive(Debug, Error)]
pub enum PromptVendorError {
    #[error(transparent)]
    Aim(#[from] AimError),
    #[error(transparent)]
    Aporia(#[from] AporiaGuardrailError),
    #[error(transparent)]
    Cato(#[from] CatoError),
    #[error(transparent)]
    DynamoAi(#[from] DynamoAiError),
    #[error(transparent)]
    EnkryptAi(#[from] EnkryptAiError),
    #[error(transparent)]
    Javelin(#[from] JavelinInitializationError),
    #[error("{0} must be a nonnegative number of seconds")]
    Timeout(&'static str, #[source] TryFromFloatSecsError),
    #[error(
        "{vendor} API key is required. Set {variable} environment variable or pass api_key parameter."
    )]
    MissingApiKey {
        vendor: &'static str,
        variable: &'static str,
    },
    #[error("{0} has an invalid value: {1}")]
    InvalidParam(&'static str, String),
}

impl PromptVendorError {
    // LiteLLM skips only ValueError/TypeError initializer failures, not the four vendor missing cases.
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Aim(AimError::MissingSecrets)
            | Self::Aporia(AporiaGuardrailError::MissingEnvironment { .. })
            | Self::Cato(CatoError::MissingApiKey)
            | Self::Javelin(JavelinInitializationError::MissingGuardName) => false,
            Self::Aim(_)
            | Self::Javelin(JavelinInitializationError::Guardrail(_))
            | Self::Aporia(_)
            | Self::Cato(_)
            | Self::DynamoAi(_)
            | Self::EnkryptAi(_)
            | Self::Timeout(_, _)
            | Self::MissingApiKey { .. }
            | Self::InvalidParam(_, _) => true,
        }
    }
}
