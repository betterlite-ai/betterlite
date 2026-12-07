use async_trait::async_trait;
use betterlite_mcp::server_record::MCPServer;

use crate::mcp::ops_auth::HeaderInput;

// LiteLLM's _list_tools_before_first_call: list the server with the caller's own credentials
#[async_trait]
pub trait ToolWarmUp: Send + Sync {
    async fn list_before_call(
        &self,
        server: &MCPServer,
        tool_name: &str,
        allowed: &[MCPServer],
        headers: &HeaderInput<'_>,
    );
}

pub struct NoWarmUp;

#[async_trait]
impl ToolWarmUp for NoWarmUp {
    async fn list_before_call(
        &self,
        _server: &MCPServer,
        _tool_name: &str,
        _allowed: &[MCPServer],
        _headers: &HeaderInput<'_>,
    ) {
    }
}
