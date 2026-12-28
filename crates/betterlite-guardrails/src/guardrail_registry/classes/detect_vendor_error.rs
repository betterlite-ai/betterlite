use std::time::TryFromFloatSecsError;

use thiserror::Error;

use crate::guardrails_ai_guardrail::error::GuardrailsAiGuardrailError;
use crate::ibm_detector_client::initialization::InitializationError;
use crate::noma_lifecycle::error::NomaLifecycleError;
use crate::pangea::error::PangeaGuardrailError;
use crate::repello_lifecycle::config::RepelloLifecycleError;

#[derive(Debug, Error)]
pub enum DetectVendorError {
    #[error(transparent)]
    Ibm(#[from] InitializationError),
    #[error(
        "Couldn't get Lasso api key, either set the `LASSO_API_KEY` in the environment or pass it as a parameter to the guardrail in the config file"
    )]
    LassoMissingKey,
    #[error(transparent)]
    GuardrailsAi(#[from] GuardrailsAiGuardrailError),
    #[error(transparent)]
    Noma(#[from] NomaLifecycleError),
    #[error(transparent)]
    Pangea(#[from] PangeaGuardrailError),
    #[error(transparent)]
    Repello(#[from] RepelloLifecycleError),
    #[error("{0} must be a nonnegative number of seconds")]
    Timeout(&'static str, #[source] TryFromFloatSecsError),
    #[error("{0} has an invalid value: {1}")]
    InvalidParam(&'static str, String),
    #[error("{vendor} guardrail could not be built: {reason}")]
    Unsupported {
        vendor: &'static str,
        reason: String,
    },
}

impl DetectVendorError {
    // LiteLLM skips a config guardrail only when its initializer raises ValueError or TypeError
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Ibm(_)
            | Self::Noma(_)
            | Self::Timeout(..)
            | Self::InvalidParam(..)
            | Self::Unsupported { .. } => true,
            Self::LassoMissingKey => false,
            Self::GuardrailsAi(error) => {
                !matches!(error, GuardrailsAiGuardrailError::MissingGuardName)
            }
            Self::Pangea(error) => !matches!(error, PangeaGuardrailError::MissingSecrets),
            Self::Repello(error) => !matches!(
                error,
                RepelloLifecycleError::MissingApiKey
                    | RepelloLifecycleError::Client { .. }
                    | RepelloLifecycleError::Redactor { .. }
            ),
        }
    }
}
