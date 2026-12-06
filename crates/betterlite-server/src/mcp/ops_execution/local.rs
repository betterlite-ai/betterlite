use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_mcp::wire_compat::tool_outcome::ToolOutcome;
use secrecy::SecretString;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::upstream_auth::{Headers, RawHeaders};

pub struct LocalCall<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub server: &'call MCPServer,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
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
