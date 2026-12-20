use betterlite_openai::chat::execution::ChatError;

use betterlite_streaming::collected_assembly::CollectedAssemblyError;
use thiserror::Error;
use tokio::time::error::Elapsed;

use crate::api::api_boundaries::ApiLimitError;
use crate::api::chat_mcp_followup::ChatFollowupError;
use crate::api::responses_mcp_execute::error::ExecuteError;

#[derive(Debug, Error)]
pub enum ChatMcpError {
    #[error(transparent)]
    Execute(#[from] ExecuteError),
    #[error(transparent)]
    Followup(#[from] ChatFollowupError),
    #[error(transparent)]
    Assembly(#[from] CollectedAssemblyError),
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("MCP completion exceeded its deadline")]
    Timeout(#[from] Elapsed),
    #[error("MCP record conversion failed")]
    Record(#[from] serde_json::Error),
    #[error("completion transport failed")]
    Completion(#[from] ChatError),
}
