use std::convert::Infallible;
use std::error::Error as StdError;

use betterlite_prompts::definitions::error::DefinitionsError;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::messages_fake_stream::MessagesFakeStreamError;
use crate::api::messages_native_execute::error::MessagesExecuteError;
use crate::api::responses_mcp_discovery::error::ResponsesMcpDiscoveryError;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_selection::selection::ResponsesMcpSelectionError;

#[derive(Debug, Error)]
pub enum MessagesMcpError<DiscoveryFailure = Infallible>
where
    DiscoveryFailure: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Selection(#[from] ResponsesMcpSelectionError),
    #[error(transparent)]
    Discovery(#[from] ResponsesMcpDiscoveryError<DiscoveryFailure>),
    #[error(transparent)]
    ToolSchema(#[from] DefinitionsError),
    #[error(transparent)]
    Execution(#[from] ExecuteError),
    #[error(transparent)]
    Call(#[from] MessagesExecuteError),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error(transparent)]
    Stream(#[from] MessagesFakeStreamError),
    #[error("an mcp tool payload does not encode")]
    ToolPayload(#[from] serde_json::Error),
    #[error("the inner anthropic_messages call streamed where a response was required")]
    UnexpectedStream,
    #[error("the inner anthropic_messages call returned no result")]
    NoResult,
    #[error("the field {field} cannot be encoded as a JSON number")]
    Unrepresentable { field: &'static str },
}
