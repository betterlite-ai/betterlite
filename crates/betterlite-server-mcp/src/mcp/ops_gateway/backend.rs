use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, ReadResourceResult,
};
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use url::Url;

use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::debug::auth_diagnostics::SharedAuthDiagnostics;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_auth::{HeaderInput, PreparedHeaders};
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::types::RequestData;
use crate::mcp::ops_execution::virtual_dispatch::VirtualCall;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::ProgressSink;
use crate::mcp::ops_listing::backend::{DiscoveryItems, DiscoveryKind};
use crate::mcp::upstream_auth::{Headers, RawHeaders};

// The _list_mcp_tools arguments, with the header input the listing engine reads
pub struct ListingCall<'call> {
    pub headers: HeaderInput<'call>,
    pub names: Option<&'call [String]>,
    pub client_ip: Option<&'call str>,
    pub proxy_mode: bool,
}

// _get_allowed_mcp_servers and raise_denied_scoped_mcp_access read only these three
pub struct ScopedCall<'call> {
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub names: Option<&'call [String]>,
    pub client_ip: Option<&'call str>,
}

// mcp_get_prompt and mcp_read_resource hand the manager a server plus its prepared headers
pub struct DetailCall<'call> {
    pub server: &'call MCPServer,
    pub headers: PreparedHeaders,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
}

// The request's credentials and transport headers, the same six on every tool-call entry point
pub struct RequestCredentials<'call> {
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<&'call SecretString>,
    pub server_auth_headers: Option<&'call ServerAuthHeaders>,
    pub oauth2_headers: Option<&'call Headers>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub diagnostics: Option<&'call SharedAuthDiagnostics>,
}

// call_mcp_tool's execute_mcp_tool call once the caller has resolved the allowed servers
pub struct ToolCall<'call> {
    pub name: &'call str,
    pub arguments: Option<&'call ToolArguments>,
    pub allowed_servers: &'call [MCPServer],
    pub credentials: RequestCredentials<'call>,
    pub request_data: &'call RequestData,
    pub wire_compat: WireCompat,
    pub start_time: DateTime<FixedOffset>,
}

// _execute_mcp_tool: an authorized call, every field already resolved by the caller
pub struct ExecuteCall<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub allowed_servers: &'call [MCPServer],
    pub requested_server_id: Option<String>,
    pub credentials: RequestCredentials<'call>,
    pub guardrail_context: Option<&'call GuardrailContext>,
    pub request_data: &'call RequestData,
    pub wire_compat: WireCompat,
    pub start_time: DateTime<FixedOffset>,
}

// add_litellm_data_to_request over the synthetic /mcp/tools/call body
pub struct EnrichCall<'call> {
    pub body: RequestData,
    pub auth: &'call UserAPIKeyAuth,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
}

// The collaborators LiteLLM's operations reach: the listing engine, the server manager and the log intake
#[async_trait]
pub trait GatewayBackend: Send + Sync {
    // _list_mcp_tools: HTTP errors keep their detail, every other failure is the caller's empty listing
    async fn list_tools(
        &self,
        call: ListingCall<'_>,
        log_to_spendlogs: bool,
    ) -> Result<AggregateToolListing<MCPTool>, GatewayError>;

    async fn list_at_root(
        &self,
        call: ListingCall<'_>,
        _root: &str,
    ) -> Result<AggregateToolListing<MCPTool>, GatewayError> {
        self.list_tools(call, false).await
    }

    async fn execute_with_log(
        &self,
        call: ExecuteCall<'_>,
        _root: &str,
        _log: Option<&dyn ToolCallLog>,
    ) -> Result<ToolCallResult, GatewayError> {
        self.execute_tool(call, None).await
    }
    // _list_mcp_prompts, _list_mcp_resources and _list_mcp_resource_templates: failures are already empty
    async fn discover(&self, kind: DiscoveryKind, call: ListingCall<'_>) -> DiscoveryItems;

    // call_mcp_tool's own resolution: no client-IP filter, unlike _get_allowed_mcp_servers
    async fn call_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError>;

    // _get_allowed_mcp_servers: the union, the client-IP filter and the requested-name filter
    async fn request_scope(&self, call: ScopedCall<'_>) -> Result<Vec<MCPServer>, GatewayError>;

    // raise_denied_scoped_mcp_access: the denial is the error, since LiteLLM raises it
    async fn denial(&self, call: ScopedCall<'_>) -> GatewayError;

    // global_mcp_server_manager.get_prompt_from_server
    async fn get_prompt(
        &self,
        call: DetailCall<'_>,
        params: GetPromptRequestParams,
    ) -> Result<GetPromptResult, GatewayError>;

    // global_mcp_server_manager.read_resource_from_server
    async fn read_resource(
        &self,
        call: DetailCall<'_>,
        url: Url,
    ) -> Result<ReadResourceResult, GatewayError>;

    // execute_mcp_tool behind call_mcp_tool, including its failed-call logging and spend log
    async fn call_tool(
        &self,
        call: ToolCall<'_>,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError>;

    // execute_mcp_tool for an AuthorizedToolCall
    async fn execute_tool(
        &self,
        call: ExecuteCall<'_>,
        progress: Option<&dyn ProgressSink>,
    ) -> Result<ToolCallResult, GatewayError>;

    // _dispatch_virtual_mcp_tool: None means the name is a real tool
    async fn dispatch_virtual(
        &self,
        call: VirtualCall<'_>,
    ) -> Result<Option<CallToolResult>, GatewayError>;

    // add_litellm_data_to_request: the request metadata a tool call logs with
    async fn enrich_logging(&self, call: EnrichCall<'_>) -> Result<RequestData, GatewayError>;
}

impl<'call> RequestCredentials<'call> {
    // The context's auth, MCP headers and client ip, as every backend call's credential block
    #[must_use]
    pub fn from_context(context: &'call OperationContext) -> Self {
        Self {
            auth: context.user_api_key_auth.as_ref(),
            mcp_auth_header: context.mcp_auth_header.as_ref(),
            server_auth_headers: context.mcp_server_auth_headers.as_ref(),
            oauth2_headers: context.oauth2_headers.as_ref(),
            raw_headers: context.raw_headers.as_slice(),
            client_ip: context.client_ip.as_deref(),
            diagnostics: context.diagnostics.as_ref(),
        }
    }
}

impl<'call> EnrichCall<'call> {
    // add_litellm_data_to_request's call: the synthetic body plus the request's headers and client ip
    #[must_use]
    pub fn new(
        body: RequestData,
        auth: &'call UserAPIKeyAuth,
        context: &'call OperationContext,
    ) -> Self {
        Self {
            body,
            auth,
            raw_headers: context.raw_headers.as_slice(),
            client_ip: context.client_ip.as_deref(),
        }
    }
}

impl<'call> ScopedCall<'call> {
    #[must_use]
    pub fn from_context(context: &'call OperationContext) -> Self {
        Self {
            auth: context.user_api_key_auth.as_ref(),
            names: context.mcp_servers.as_deref(),
            client_ip: context.client_ip.as_deref(),
        }
    }
}

#[must_use]
pub const fn context_headers(context: &OperationContext) -> HeaderInput<'_> {
    HeaderInput {
        per_server: context.mcp_server_auth_headers.as_ref(),
        fallback: context.mcp_auth_header.as_ref(),
        oauth: context.oauth2_headers.as_ref(),
        raw: context.raw_headers.as_slice(),
        auth: context.user_api_key_auth.as_ref(),
        scope: None,
    }
}
