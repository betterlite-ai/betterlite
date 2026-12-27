use std::num::TryFromIntError;
use std::time::TryFromFloatSecsError;

use betterlite_logging::rubrik_delivery::error::RubrikError;
use betterlite_logging::rubrik_delivery::transport::ClientBuildError;
use rand::rngs::SysError;
use thiserror::Error;

use crate::agent_365_tokens::error::Agent365Error;
use crate::alice::error::AliceError;
use crate::azure_prompt_shield::error::PromptShieldError;
use crate::noma_v2::error::NomaV2Error;
use crate::onyx::OnyxGuardrailError;
use crate::openai_moderation::error::ModerationError;
use crate::ovalix::environment::OvalixConfigError;

// one wrapper variant per error a held scan vendor constructor can return
#[derive(Debug, Error)]
pub enum ScanVendorError {
    #[error(transparent)]
    Alice(#[from] AliceError),
    #[error(transparent)]
    Onyx(#[from] OnyxGuardrailError),
    #[error(transparent)]
    Moderation(#[from] ModerationError),
    #[error(transparent)]
    NomaV2(#[from] NomaV2Error),
    #[error(transparent)]
    Ovalix(#[from] OvalixConfigError),
    #[error(transparent)]
    Rubrik(#[from] RubrikError),
    #[error(transparent)]
    RubrikClient(#[from] ClientBuildError),
    #[error("the Rubrik event sampler could not be seeded from the OS: {0}")]
    RubrikSampler(#[from] SysError),
    #[error(transparent)]
    PromptShield(#[from] PromptShieldError),
    #[error(transparent)]
    Agent365(#[from] Agent365Error),
    #[error("guardrail kind is not a scan vendor")]
    NotScanVendor,
    #[error("{field} has an invalid value: {detail}")]
    InvalidParam { field: &'static str, detail: String },
    #[error("{field} must be a nonnegative number of seconds")]
    InvalidTimeout {
        field: &'static str,
        #[source]
        source: TryFromFloatSecsError,
    },
    #[error("{field} has an invalid value")]
    InvalidField {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("{field} {value} is out of range")]
    OutOfRange {
        field: &'static str,
        value: i64,
        #[source]
        source: TryFromIntError,
    },
}
impl ScanVendorError {
    // LiteLLM skips a config guardrail only when its initializer raises ValueError or TypeError
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Alice(error) => !matches!(error, AliceError::MissingSecrets),
            Self::Onyx(error) => matches!(
                error,
                OnyxGuardrailError::MissingApiKey
                    | OnyxGuardrailError::TimeoutNotInteger(_, _)
                    | OnyxGuardrailError::TimeoutNegative(_, _)
                    | OnyxGuardrailError::UnrepresentableTimeout { .. }
            ),
            Self::Moderation(error) => matches!(
                error,
                ModerationError::MissingApiKey | ModerationError::Secret(_)
            ),
            Self::NomaV2(error) => matches!(
                error,
                NomaV2Error::MissingApiKey
                    | NomaV2Error::Param { .. }
                    | NomaV2Error::Environment(_)
                    | NomaV2Error::Timeout { .. }
                    | NomaV2Error::Base { .. }
            ),
            // OvalixGuardrailMissingSecrets is a plain Exception, outside the startup handler's ValueError catch
            Self::Ovalix(_)
            | Self::RubrikClient(_)
            | Self::RubrikSampler(_)
            | Self::NotScanVendor => false,
            Self::Rubrik(error) => matches!(
                error,
                RubrikError::MissingWebhookUrl | RubrikError::InvalidApiKey { .. }
            ),
            Self::PromptShield(error) => prompt_shield_skips_startup(error),
            Self::Agent365(Agent365Error::Guardrail(_) | Agent365Error::Timeout { .. })
            | Self::InvalidParam { .. }
            | Self::InvalidTimeout { .. }
            | Self::InvalidField { .. }
            | Self::OutOfRange { .. } => true,
        }
    }
}

// the Prompt Shield errors its initializer raises as ValueError, the ones the startup handler skips
const fn prompt_shield_skips_startup(error: &PromptShieldError) -> bool {
    matches!(
        error,
        PromptShieldError::UnsetSecret { .. }
            | PromptShieldError::Secret(_)
            | PromptShieldError::InvalidCostTier { .. }
            | PromptShieldError::PaidTierWithoutPrice
            | PromptShieldError::PriceNotANumber { .. }
            | PromptShieldError::InvalidPrice { .. }
            | PromptShieldError::ApiVersionNotAString { .. }
            | PromptShieldError::InvalidTimeout { .. }
            | PromptShieldError::Base(_)
    )
}
