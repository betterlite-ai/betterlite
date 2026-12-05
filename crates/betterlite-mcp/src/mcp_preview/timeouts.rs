use std::time::{Duration, TryFromFloatSecsError};

use betterlite_config::sections::mcp_tool_helpers::Settings;
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub client: Duration,
    pub listing: Duration,
}

#[derive(Debug, Error)]
pub enum TimeoutError {
    #[error("invalid MCP timeout")]
    Invalid(#[from] TryFromFloatSecsError),
}

impl TryFrom<&Settings> for Timeouts {
    type Error = TimeoutError;

    fn try_from(settings: &Settings) -> Result<Self, Self::Error> {
        Ok(Self {
            client: Duration::try_from_secs_f64(settings.client_timeout)?,
            listing: Duration::try_from_secs_f64(settings.tool_listing_timeout)?,
        })
    }
}
