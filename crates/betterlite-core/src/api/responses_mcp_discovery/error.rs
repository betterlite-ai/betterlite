use std::convert::Infallible;
use std::error::Error as StdError;

use betterlite_logging::logging_metadata::tags::TagError;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::responses_parameters::error::ResponsesParametersError;

// The discovery failures that happen before any gateway port is called.
#[derive(Debug, Error)]
pub enum ResponsesMcpDiscoveryPreparationError {
    #[error(transparent)]
    Parameters(#[from] ResponsesParametersError),
    #[error(transparent)]
    Tags(#[from] TagError),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("an mcp discovery payload does not encode")]
    Payload(#[from] serde_json::Error),
    #[error("{field} must be a list of guardrail selections")]
    GuardrailsNotList { field: &'static str },
    #[error("{field} must be an object")]
    GuardrailConfigNotObject { field: &'static str },
}

// A port failure stays typed, so a caller can read the gateway adapter's own error, and is kept as the source.
#[derive(Debug, Error)]
pub enum ResponsesMcpDiscoveryError<PortFailure = Infallible>
where
    PortFailure: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Preparation(#[from] ResponsesMcpDiscoveryPreparationError),
    #[error("the mcp tool listing failed")]
    Listing(#[source] PortFailure),
    #[error("the allowed mcp server read failed")]
    AllowedServers(#[source] PortFailure),
}
