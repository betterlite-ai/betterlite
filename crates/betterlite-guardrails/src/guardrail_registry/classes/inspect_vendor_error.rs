use crate::cisco_inspection::construct::ConstructError as CiscoConstructError;
use crate::panw_prisma_airs::construct::ConstructError as PanwConstructError;
use crate::straiker::delivery::attempts::RandomError;
use crate::straiker::delivery::blocked_turns::BlockedTurnError;
use crate::straiker::delivery::settings::SettingsError as StraikerSettingsError;
use std::time::TryFromFloatSecsError;
use thiserror::Error;
#[derive(Debug, Error)]
pub enum InspectVendorError {
    #[error(
        "Cisco AI Defense API key is required. Set `CISCO_AI_DEFENSE_API_KEY` in the environment or pass `api_key` in the guardrail config."
    )]
    CiscoMissingSecrets,
    #[error(transparent)]
    Cisco(#[from] CiscoConstructError),
    #[error(transparent)]
    Panw(#[from] PanwConstructError),
    #[error("{0} must be a nonnegative number of seconds")]
    Timeout(&'static str, #[source] TryFromFloatSecsError),
    #[error(transparent)]
    StraikerSettings(#[from] StraikerSettingsError),
    #[error(transparent)]
    StraikerRandom(#[from] RandomError),
    #[error(transparent)]
    StraikerBlocked(#[from] BlockedTurnError),
    #[error("{0} has an invalid value: {1}")]
    InvalidParam(&'static str, String),
}
impl InspectVendorError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        matches!(
            self,
            Self::Panw(PanwConstructError::MissingApiKey)
                | Self::Timeout(..)
                | Self::StraikerSettings(_)
                | Self::InvalidParam(..)
        )
    }
}
