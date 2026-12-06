use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use secrecy::SecretString;

use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::upstream_auth::{Headers, RawHeaders};

pub struct ManagedCall<'call> {
    pub server_name: &'call str,
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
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
