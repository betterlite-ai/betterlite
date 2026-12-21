use std::time::TryFromFloatSecsError;

use betterlite_logging::rubrik_delivery::error::RubrikError;
use betterlite_logging::rubrik_delivery::transport::ClientBuildError;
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
    #[error(transparent)]
    PromptShield(#[from] PromptShieldError),
    #[error(transparent)]
    Agent365(#[from] Agent365Error),
    #[error("{field} has an invalid value: {detail}")]
    InvalidParam { field: &'static str, detail: String },
    #[error("{field} must be a nonnegative number of seconds")]
    InvalidTimeout {
        field: &'static str,
        #[source]
        source: TryFromFloatSecsError,
    },
}

impl ScanVendorError {
    // LiteLLM skips a config guardrail only when its initializer raises ValueError or TypeError
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::Alice(AliceError::MissingSecrets) => false,
            Self::Alice(_) => true,
            Self::Onyx(
                OnyxGuardrailError::MissingApiKey
                | OnyxGuardrailError::TimeoutNotInteger(_, _)
                | OnyxGuardrailError::TimeoutNegative(_, _)
                | OnyxGuardrailError::UnrepresentableTimeout { .. },
            ) => true,
            Self::Onyx(_) => false,
            Self::Moderation(ModerationError::MissingApiKey) => true,
            Self::Moderation(_) => false,
            Self::NomaV2(
                NomaV2Error::MissingApiKey
                | NomaV2Error::Param { .. }
                | NomaV2Error::Environment(_)
                | NomaV2Error::Timeout { .. }
                | NomaV2Error::Base { .. },
            ) => true,
            Self::NomaV2(_) => false,
            // OvalixGuardrailMissingSecrets is a plain Exception, outside the startup handler's ValueError catch
            Self::Ovalix(_) => false,
            Self::Rubrik(RubrikError::MissingWebhookUrl | RubrikError::InvalidApiKey { .. }) => {
                true
            }
            Self::Rubrik(_) | Self::RubrikClient(_) => false,
            Self::PromptShield(
                PromptShieldError::UnsetSecret { .. }
                | PromptShieldError::InvalidCostTier { .. }
                | PromptShieldError::PaidTierWithoutPrice
                | PromptShieldError::PriceNotANumber { .. }
                | PromptShieldError::InvalidPrice { .. }
                | PromptShieldError::ApiVersionNotAString { .. }
                | PromptShieldError::InvalidTimeout { .. }
                | PromptShieldError::Base(_),
            ) => true,
            Self::PromptShield(_) => false,
            Self::Agent365(Agent365Error::Guardrail(_) | Agent365Error::Timeout { .. }) => true,
            Self::InvalidParam { .. } | Self::InvalidTimeout { .. } => true,
        }
    }
}
