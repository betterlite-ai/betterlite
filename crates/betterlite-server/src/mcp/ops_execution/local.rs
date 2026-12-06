use async_trait::async_trait;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_mcp::wire_compat::tool_outcome::ToolOutcome;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::calls::CallContext;

pub struct LocalCall<'call> {
    pub context: CallContext<'call>,
    pub name: &'call str,
    pub arguments: ToolArguments,
    pub server: Option<&'call MCPServer>,
}

#[async_trait]
pub trait LocalTools: Send + Sync {
    fn exposes(&self, name: &str) -> bool;

    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError>;
}

#[derive(Debug, thiserror::Error)]
pub enum LocalToolError {
    #[error("Tool '{0}' not found")]
    NotFound(String),
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error("{0}")]
    Failed(String),
}

pub struct NoLocalTools;

#[async_trait]
impl LocalTools for NoLocalTools {
    fn exposes(&self, _name: &str) -> bool {
        false
    }

    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError> {
        Err(LocalToolError::NotFound(request.name.to_owned()))
    }
}
