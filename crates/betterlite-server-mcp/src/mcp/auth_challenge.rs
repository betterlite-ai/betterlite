pub mod init_scope;
pub mod preemptive;
pub mod probe;
mod tests;

use std::future::Future;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::server_record::MCPServer;
use http::HeaderMap;
use secrecy::SecretString;

use crate::mcp::transport_checks::McpHttpError;
use preemptive::PreemptiveInput;
use probe::ProbeAnswer;

#[derive(Clone, Copy)]
pub struct RequestView<'request> {
    pub base_url: &'request str,
    pub route_path: &'request str,
    // Well-known route registrations use the configured scalar root.
    pub root_path: &'request str,
    pub effective_root_path: &'request str,
    pub headers: &'request HeaderMap,
}

#[derive(Clone, Copy)]
pub struct RequestScope<'request> {
    pub auth: Option<&'request UserAPIKeyAuth>,
    pub mcp_servers: Option<&'request [String]>,
    pub client_ip: Option<&'request str>,
}

// Native futures carry Send so B8727 can await these ports inside the HTTP service.
pub trait ChallengePorts: Send + Sync {
    fn server_by_name(
        &self,
        name: &str,
        client_ip: Option<&str>,
    ) -> impl Future<Output = Result<Option<MCPServer>, McpHttpError>> + Send;
    fn ensure_discovered(
        &self,
        server: MCPServer,
    ) -> impl Future<Output = Result<MCPServer, McpHttpError>> + Send;
    fn has_user_oauth_token(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, McpHttpError>> + Send;
    fn preflight_token_exchange(
        &self,
        server: &MCPServer,
        input: &PreemptiveInput<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send;
    fn token_exchange_challenge(
        &self,
        server: &MCPServer,
        root_path: &str,
    ) -> impl Future<Output = McpHttpError> + Send;
    fn allowed_servers(
        &self,
        scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, McpHttpError>> + Send;
    fn refuse_empty_initialize(
        &self,
        allowed: &[MCPServer],
        scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send;
    fn cache_instructions(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send;
    fn merge_instructions(
        &self,
        allowed: &[MCPServer],
    ) -> impl Future<Output = Result<Option<String>, McpHttpError>> + Send;
    // The adapter returns every HTTP status and converts network failures to (200, None).
    fn probe(
        &self,
        url: &str,
        authorization: &SecretString,
        timeout: Duration,
    ) -> impl Future<Output = ProbeAnswer> + Send;
}
