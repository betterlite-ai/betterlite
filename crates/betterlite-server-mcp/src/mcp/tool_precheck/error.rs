use std::error::Error as StdError;

use betterlite_logging::analytics::python::FormatError;
use thiserror::Error;

use crate::mcp::hook_payloads::error::HookPayloadError;
use crate::mcp::tool_precheck::records::RecordError;
use crate::mcp::transport_checks::McpHttpError;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

#[derive(Debug, Error)]
pub enum CheckError {
    #[error("the MCP tool call was denied")]
    Denied(McpHttpError),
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

impl CheckError {
    #[must_use]
    pub const fn denial(&self) -> Option<&McpHttpError> {
        match self {
            Self::Denied(error) => Some(error),
            Self::Hooks(_)
            | Self::Payload(_)
            | Self::Data(_)
            | Self::HookData(_)
            | Self::Format(_)
            | Self::Record(_) => None,
        }
    }
}

// the key and team permission failure keeps its concrete type, so a caller can match what the access read returned
#[derive(Debug, Error)]
pub enum PreCheckError<Access>
where
    Access: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Check(#[from] CheckError),
    // Access can be CheckError, so this variant has no From impl and its call site names it
    #[error("the key and team tool permission could not be read")]
    Access(#[source] Access),
}

impl<Access: StdError + Send + Sync + 'static> PreCheckError<Access> {
    #[must_use]
    pub const fn denial(&self) -> Option<&McpHttpError> {
        match self {
            Self::Check(error) => error.denial(),
            Self::Access(_) => None,
        }
    }
}
