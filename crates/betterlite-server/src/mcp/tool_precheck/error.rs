use std::error::Error as StdError;

use betterlite_logging::analytics::python::FormatError;
use betterlite_mcp::tool_access::ToolAccessError;
use thiserror::Error;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::hook_payloads::error::HookPayloadError;
use crate::mcp::tool_precheck::records::RecordError;
use crate::mcp::transport_checks::McpHttpError;

#[derive(Debug, Error)]
pub enum PreCheckError {
    #[error("the MCP tool call was denied")]
    Denied(McpHttpError),
    #[error("the key and team tool permission could not be read: {0}")]
    Access(#[from] KeyTeamAccessError),
    #[error(transparent)]
    Hooks(#[from] ProxyHookError),
    #[error("the MCP guardrail request could not be built")]
    Payload(#[from] HookPayloadError),
    #[error("the MCP guardrail request data could not be written as JSON")]
    Data(#[source] serde_json::Error),
    #[error("the MCP guardrail hook data could not be read")]
    HookData(#[source] serde_json::Error),
    #[error("the disallowed tool parameters could not be formatted")]
    Format(#[from] FormatError),
    #[error(transparent)]
    Record(#[from] RecordError),
}

impl PreCheckError {
    #[must_use]
    pub fn denial(&self) -> Option<&McpHttpError> {
        match self {
            Self::Denied(error) => Some(error),
            Self::Access(_)
            | Self::Hooks(_)
            | Self::Payload(_)
            | Self::Data(_)
            | Self::HookData(_)
            | Self::Format(_)
            | Self::Record(_) => None,
        }
    }
}

#[derive(Debug, Error)]
#[error("the key and team tool permission could not be read")]
pub struct KeyTeamAccessError(#[source] Box<dyn StdError + Send + Sync>);

impl KeyTeamAccessError {
    #[must_use]
    pub fn from_source<Source>(source: Source) -> Self
    where
        Source: StdError + Send + Sync + 'static,
    {
        Self(Box::new(source))
    }
}

impl<Read, Ceiling> From<ToolAccessError<Read, Ceiling>> for KeyTeamAccessError
where
    Read: StdError + Send + Sync + 'static,
    Ceiling: StdError + Send + Sync + 'static,
{
    fn from(error: ToolAccessError<Read, Ceiling>) -> Self {
        Self::from_source(error)
    }
}
