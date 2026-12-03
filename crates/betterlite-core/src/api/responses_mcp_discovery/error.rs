use std::error::Error as StdError;

use betterlite_logging::logging_metadata::tags::TagError;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::responses_parameters::error::ResponsesParametersError;

// a port failure keeps its source but not its type, since the gateway adapter's error type is not known here
#[derive(Debug, Error)]
pub enum ResponsesMcpDiscoveryError {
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
    #[error("the mcp tool listing failed")]
    Listing(#[source] Box<dyn StdError + Send + Sync>),
    #[error("the allowed mcp server read failed")]
    AllowedServers(#[source] Box<dyn StdError + Send + Sync>),
}
