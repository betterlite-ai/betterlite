use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::acting::ActingPorts;
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::headers::McpRequestHeaders;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use serde::Serialize;

use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_execution::logging::ToolCallLog;
use crate::mcp::ops_execution::types::RequestData;
use crate::mcp::upstream_auth::{Headers as UpstreamHeaders, RawHeaders as UpstreamRawHeaders};

use super::failure::ToolCallFailure;

// _stamp_mcp_tool_metadata writes exactly these two keys into model_call_details
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolCallMetadata {
    pub name: String,
    pub mcp_server_name: String,
}

// litellm_logging_obj as the REST endpoint uses it: the failure hooks and the metadata stamp
pub trait CallLog: Send + Sync {
    fn logging(&self) -> &dyn ToolCallLog;
    fn stamp_tool_metadata(&self, metadata: &ToolCallMetadata);
}

// B8802's pre-call output builds the call handle; a pre-call failure has only the data to build the failure handle from
pub trait ToolCallLogs: Send + Sync {
    fn call_log(&self, logging: LoggingState, data: &RequestData) -> Box<dyn CallLog>;
    fn failure_log(&self, data: &RequestData) -> Box<dyn CallLog>;
}

// The named arguments of execute_mcp_tool; the adapter maps them onto B8198's Call with WireCompat::Legacy
pub struct ExecuteToolCall<'call> {
    pub log: &'call dyn ToolCallLog,
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub allowed_servers: &'call [MCPServer],
    pub requested_server_id: &'call str,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub mcp_auth_header: Option<&'call SecretString>,
    pub server_auth_headers: &'call ServerAuthHeaders,
    pub oauth2_headers: Option<&'call UpstreamHeaders>,
    pub raw_headers: &'call UpstreamRawHeaders,
    pub root: Option<&'call str>,
    pub client_ip: Option<&'call str>,
    pub guardrail_context: &'call GuardrailContext,
    pub request_data: &'call RequestData,
    pub start_time: DateTime<FixedOffset>,
}

// The four handlers _handle_virtual_mcp_tool reaches; the adapter supplies their request context
pub struct VirtualSearchCall<'call> {
    pub tool_name: &'call str,
    pub query: &'call str,
    // the raw value: the handler coerces it with its default
    pub top_k: Option<&'call Json>,
    pub auth: &'call UserAPIKeyAuth,
    pub root: Option<&'call str>,
    pub client_ip: Option<&'call str>,
    pub mcp: &'call McpRequestHeaders,
    pub oauth2_headers: &'call BTreeMap<String, SecretString>,
}

pub struct VirtualToolCallRequest<'call> {
    pub tool_name: &'call str,
    pub arguments: &'call ToolArguments,
    pub auth: &'call UserAPIKeyAuth,
    pub root: Option<&'call str>,
    pub client_ip: Option<&'call str>,
    pub mcp: &'call McpRequestHeaders,
    pub oauth2_headers: &'call BTreeMap<String, SecretString>,
    pub guardrail_context: &'call GuardrailContext,
    pub log: &'call dyn CallLog,
    pub request_data: &'call RequestData,
}

#[async_trait]
pub trait ToolCallPorts: Send + Sync {
    async fn reject_client(
        &self,
        headers: &RawHeaders,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RestAccessError>;

    // MCPRequestContext.resolve_guardrail_context belongs to the shared pre-call service
    fn resolve_guardrail_context(&self, data: &JsonMap) -> GuardrailContext;

    async fn execute_mcp_tool(
        &self,
        call: ExecuteToolCall<'_>,
    ) -> Result<ToolCallResult, ToolCallFailure>;

    async fn virtual_search(
        &self,
        call: VirtualSearchCall<'_>,
    ) -> Result<CallToolResult, ToolCallFailure>;

    async fn virtual_tool_call(
        &self,
        call: VirtualToolCallRequest<'_>,
    ) -> Result<CallToolResult, ToolCallFailure>;
}

pub trait ToolCallDeps: ToolCallPorts + AccessContexts + ActingPorts + UserTokenReads {}

impl<T> ToolCallDeps for T where T: ToolCallPorts + AccessContexts + ActingPorts + UserTokenReads {}
