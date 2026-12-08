use std::collections::BTreeMap;
use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, TextContent};
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, FixedOffset};

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::logging::{LogError, ToolCallLog};
use crate::mcp::ops_execution::virtual_calls::{
    build_logging, coerce_top_k, dispatch_proxy, stored_object, text_field,
};
use crate::mcp::search_handlers::error::SearchHandlerError;
use crate::mcp::search_handlers::types::{
    AgentSearchRequest, McpToolSearchRequest, SkillSearchRequest,
};
use crate::mcp::tool_search::{
    AGENT_SEARCH_TOOL_NAME, MCP_PROXY_CALL_TOOL_NAME, MCP_PROXY_SCHEMA_TOOL_NAME,
    MCP_PROXY_SEARCH_TOOL_NAME, MCP_TOOL_CALL_TOOL_NAME, MCP_TOOL_SEARCH_TOOL_NAME,
    SKILL_SEARCH_TOOL_NAME,
};
use crate::mcp::upstream_auth::RawHeaders;

// LiteLLM's DEFAULT_AGENT_SEARCH_TOP_K and DEFAULT_SKILL_SEARCH_TOP_K
const DEFAULT_SEARCH_TOP_K: i64 = 5;
const UNAVAILABLE_ON_PROXY: &str = "is unavailable on /mcp/proxy";
const REQUIRES_TOOL_SEARCH: &str = "requires mcp_tool_search_enabled on the key";

// The five handlers _dispatch_virtual_mcp_tool reaches; the adapter supplies their request context
#[async_trait]
pub trait VirtualTools: Send + Sync {
    async fn proxy(
        &self,
        request: VirtualProxyCall<'_>,
    ) -> Result<CallToolResult, SearchHandlerError>;
    async fn tool_search(
        &self,
        request: McpToolSearchRequest<'_>,
    ) -> Result<CallToolResult, SearchHandlerError>;
    async fn agent_search(
        &self,
        request: AgentSearchRequest<'_>,
    ) -> Result<CallToolResult, SearchHandlerError>;
    async fn skill_search(
        &self,
        request: SkillSearchRequest<'_>,
    ) -> Result<CallToolResult, SearchHandlerError>;
    async fn tool_call(
        &self,
        request: VirtualToolCall<'_>,
    ) -> Result<CallToolResult, SearchHandlerError>;
}

// LiteLLM passes litellm_logging_obj on to handle_mcp_proxy_tool and handle_mcp_tool_call
pub struct VirtualProxyCall<'call> {
    pub name: &'call str,
    pub arguments: &'call BTreeMap<String, StoredJson>,
    pub logging: Option<&'call dyn ToolCallLog>,
}

pub struct VirtualToolCall<'call> {
    pub tool_name: &'call str,
    pub arguments: &'call BTreeMap<String, StoredJson>,
    pub logging: Option<&'call dyn ToolCallLog>,
}

pub struct VirtualLoggingRequest<'call> {
    pub name: &'call str,
    pub arguments: &'call ToolArguments,
    pub auth: &'call UserAPIKeyAuth,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
}

// LiteLLM's _build_virtual_call_logging_obj: the pre-call pipeline returns the logging handle
#[async_trait]
pub trait VirtualLogging: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    async fn build(
        &self,
        request: VirtualLoggingRequest<'_>,
    ) -> Result<Box<dyn ToolCallLog>, Self::Error>;
}

pub struct VirtualCall<'call> {
    pub name: &'call str,
    pub arguments: Option<&'call ToolArguments>,
    pub auth: Option<&'call UserAPIKeyAuth>,
    pub raw_headers: &'call RawHeaders,
    pub client_ip: Option<&'call str>,
    pub mcp_proxy_mode: bool,
    pub start_time: DateTime<FixedOffset>,
}

#[derive(Debug, thiserror::Error)]
pub enum VirtualError<BuildError>
where
    BuildError: StdError + Send + Sync + 'static,
{
    #[error(transparent)]
    Handler(#[from] SearchHandlerError),
    #[error(transparent)]
    Log(#[from] LogError),
    #[error("an MCP virtual tool call requires an authenticated key")]
    MissingAuth,
    #[error(transparent)]
    Build(BuildError),
}

// LiteLLM's _dispatch_virtual_mcp_tool: a proxy-mode request never falls through to real tools
pub async fn dispatch_virtual_mcp_tool<Tools, Logging>(
    tools: &Tools,
    logging: &Logging,
    call: VirtualCall<'_>,
) -> Result<Option<CallToolResult>, VirtualError<Logging::Error>>
where
    Tools: VirtualTools,
    Logging: VirtualLogging,
{
    let name = call.name;
    let arguments = call.arguments.cloned().unwrap_or_default();
    if call.mcp_proxy_mode && !is_proxy_tool(name) {
        return Ok(Some(error_result(format!(
            "Tool {name} {UNAVAILABLE_ON_PROXY}"
        ))));
    }
    if call.mcp_proxy_mode {
        return dispatch_proxy(tools, logging, &call, &arguments).await;
    }
    if !is_virtual_tool(name) {
        return Ok(None);
    }
    dispatch_virtual_name(tools, logging, &call, &arguments).await
}

// The virtual tool behind a non-proxy name: search, agent and skill handlers, then the tool-call handler
async fn dispatch_virtual_name<Tools, Logging>(
    tools: &Tools,
    logging: &Logging,
    call: &VirtualCall<'_>,
    arguments: &ToolArguments,
) -> Result<Option<CallToolResult>, VirtualError<Logging::Error>>
where
    Tools: VirtualTools,
    Logging: VirtualLogging,
{
    let name = call.name;
    if !tool_search_enabled(call.auth) {
        return Ok(Some(error_result(format!(
            "Tool {name} {REQUIRES_TOOL_SEARCH}"
        ))));
    }
    if name == MCP_TOOL_SEARCH_TOOL_NAME {
        let request = McpToolSearchRequest {
            query: text_field(arguments, "query").unwrap_or_default(),
            top_k: coerce_top_k(arguments.get("top_k"), DEFAULT_SEARCH_TOP_K),
        };
        return Ok(Some(tools.tool_search(request).await?));
    }
    let Some(auth) = call.auth else {
        return Err(VirtualError::MissingAuth);
    };
    if let Some(reply) = search_reply(tools, name, arguments).await {
        return Ok(Some(reply?));
    }
    let log = build_logging(logging, call, arguments, auth).await?;
    let tool_arguments = stored_object(arguments.get("arguments"));
    let request = VirtualToolCall {
        tool_name: text_field(arguments, "tool_name").unwrap_or_default(),
        arguments: &tool_arguments,
        logging: Some(&*log),
    };
    Ok(Some(tools.tool_call(request).await?))
}

// The agent and skill searches need an authenticated key, unlike the plain tool search
async fn search_reply<Tools>(
    tools: &Tools,
    name: &str,
    arguments: &ToolArguments,
) -> Option<Result<CallToolResult, SearchHandlerError>>
where
    Tools: VirtualTools,
{
    if name == AGENT_SEARCH_TOOL_NAME {
        let request = AgentSearchRequest {
            query: text_field(arguments, "query").unwrap_or_default(),
            top_k: coerce_top_k(arguments.get("top_k"), DEFAULT_SEARCH_TOP_K),
        };
        return Some(tools.agent_search(request).await);
    }
    if name != SKILL_SEARCH_TOOL_NAME {
        return None;
    }
    let request = SkillSearchRequest {
        query: text_field(arguments, "query").unwrap_or_default(),
        top_k: coerce_top_k(arguments.get("top_k"), DEFAULT_SEARCH_TOP_K),
    };
    Some(tools.skill_search(request).await)
}

fn is_proxy_tool(name: &str) -> bool {
    matches!(
        name,
        MCP_PROXY_SEARCH_TOOL_NAME | MCP_PROXY_SCHEMA_TOOL_NAME | MCP_PROXY_CALL_TOOL_NAME
    )
}

fn is_virtual_tool(name: &str) -> bool {
    matches!(
        name,
        MCP_TOOL_SEARCH_TOOL_NAME
            | MCP_TOOL_CALL_TOOL_NAME
            | AGENT_SEARCH_TOOL_NAME
            | SKILL_SEARCH_TOOL_NAME
    )
}

// LiteLLM reads mcp_tool_search_enabled off the key's object permission; an absent value disables it
pub(crate) fn tool_search_enabled(auth: Option<&UserAPIKeyAuth>) -> bool {
    let Some(key_auth) = auth else {
        return false;
    };
    match McpAuth::from_auth(key_auth) {
        Ok(record) => record
            .object_permission
            .and_then(|permission| permission.mcp_tool_search_enabled)
            .unwrap_or(false),
        Err(_error) => false,
    }
}

fn error_result(text: String) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text,
            extra: Object::new(),
        })],
        is_error: true,
        structured_content: None,
        meta: None,
    }
}
