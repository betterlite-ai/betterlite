use crate::mcp::tool_call::error::DispatchError;
use async_trait::async_trait;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;

use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_execution::calls::CallContext;

pub struct ManagedCall<'call> {
    pub context: CallContext<'call>,
    pub server_name: &'call str,
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub guardrail_context: Option<&'call GuardrailContext>,
}

// The manager's call_tool (B8465): resolution, BYOK, pre-call checks and the upstream call live behind it
#[async_trait]
pub trait ManagedTools: Send + Sync {
    async fn call(&self, request: ManagedCall<'_>) -> Result<ToolCallResult, ManagedError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ManagedError {
    #[error(transparent)]
    Dispatch(#[from] Box<DispatchError<RestAccessError>>),
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error("{0}")]
    Failed(String),
}

pub struct NoManagedTools;

#[async_trait]
impl ManagedTools for NoManagedTools {
    async fn call(&self, request: ManagedCall<'_>) -> Result<ToolCallResult, ManagedError> {
        Err(ManagedError::Failed(format!(
            "MCP server '{}' is not managed here",
            request.server_name
        )))
    }
}
