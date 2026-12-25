use thiserror::Error;
use tokio::time::error::Elapsed;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::response_id_traversal::response_id::ResponseRewriteError;
use crate::api::responses_mcp_events::error::McpEventError;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_input::FollowUpInputError;
use crate::api::responses_mcp_stream_round::error::RoundError;
use crate::api::responses_mcp_tool_selection::ToolSelectionError;

#[derive(Debug, Error)]
pub enum LoopError {
    #[error("the client cancelled the MCP stream")]
    Cancelled,
    #[error(transparent)]
    Timeout(#[from] Elapsed),
    #[error(transparent)]
    Round(#[from] RoundError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Event(#[from] McpEventError),
    #[error(transparent)]
    Selection(#[from] ToolSelectionError),
    #[error(transparent)]
    Followup(#[from] FollowUpInputError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error(transparent)]
    Execute(#[from] ExecuteError),
    #[error("tool arguments must be a string")]
    Arguments,
}
