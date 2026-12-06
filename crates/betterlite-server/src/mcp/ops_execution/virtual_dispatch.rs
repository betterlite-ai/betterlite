use std::collections::BTreeMap;
use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, TextContent};
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, FixedOffset, Utc};

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::logging::{
    LogError, ToolCallLog, fire_mcp_tool_call_failure_logging, fire_mcp_tool_call_logging,
};
use crate::mcp::ops_execution::types::{CallFailure, RequestData};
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

// The virtual path hands its logging object to the proxy handler and to the real mcp_tool_call,
// as litellm_logging_obj reaches handle_mcp_tool_call in LiteLLM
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
    if call.mcp_proxy_mode {
        if !is_proxy_tool(name) {
            return Ok(Some(error_result(format!(
                "Tool {name} {UNAVAILABLE_ON_PROXY}"
            ))));
        }
        return dispatch_proxy(tools, logging, &call, &arguments).await;
    }
    if !is_virtual_tool(name) {
        return Ok(None);
    }
    if !tool_search_enabled(call.auth) {
        return Ok(Some(error_result(format!(
            "Tool {name} {REQUIRES_TOOL_SEARCH}"
        ))));
    }
    dispatch_virtual(tools, logging, &call, &arguments).await
}

async fn dispatch_proxy<Tools, Logging>(
    tools: &Tools,
    logging: &Logging,
    call: &VirtualCall<'_>,
    arguments: &ToolArguments,
) -> Result<Option<CallToolResult>, VirtualError<Logging::Error>>
where
    Tools: VirtualTools,
    Logging: VirtualLogging,
{
    let Some(auth) = call.auth else {
        return Err(VirtualError::MissingAuth);
    };
    let log = if call.name == MCP_PROXY_CALL_TOOL_NAME {
        let request = VirtualLoggingRequest {
            name: call.name,
            arguments,
            auth,
            raw_headers: call.raw_headers,
            client_ip: call.client_ip,
        };
        let built: Box<dyn ToolCallLog> =
            logging.build(request).await.map_err(VirtualError::Build)?;
        Some(built)
    } else {
        None
    };
    let stored = stored_map(arguments);
    let request_data = proxy_request_data(call.name, call.arguments);
    let start = call.start_time;
    let result = match tools
        .proxy(VirtualProxyCall {
            name: call.name,
            arguments: &stored,
            logging: log.as_deref(),
        })
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if let Some(handle) = &log {
                let failure = CallFailure::new("HTTPException", &error.detail(), "");
                fire_mcp_tool_call_failure_logging(
                    handle.as_ref(),
                    &failure,
                    start,
                    Utc::now().fixed_offset(),
                    Some(auth),
                    &request_data,
                )
                .await;
            }
            return Err(VirtualError::Handler(error));
        }
    };
    let Some(handle) = &log else {
        return Ok(Some(result));
    };
    let result = fire_mcp_tool_call_logging(
        handle.as_ref(),
        result,
        start,
        Utc::now().fixed_offset(),
        Some(auth),
        &request_data,
    )
    .await?;
    Ok(Some(result))
}

async fn dispatch_virtual<Tools, Logging>(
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
    if name == MCP_TOOL_SEARCH_TOOL_NAME {
        let request = McpToolSearchRequest {
            query: query_text(arguments),
            top_k: coerce_top_k(arguments.get("top_k"), DEFAULT_SEARCH_TOP_K),
        };
        return Ok(Some(tools.tool_search(request).await?));
    }
    let Some(auth) = call.auth else {
        return Err(VirtualError::MissingAuth);
    };
    if name == AGENT_SEARCH_TOOL_NAME {
        let request = AgentSearchRequest {
            query: query_text(arguments),
            top_k: coerce_top_k(arguments.get("top_k"), DEFAULT_SEARCH_TOP_K),
        };
        return Ok(Some(tools.agent_search(request).await?));
    }
    if name == SKILL_SEARCH_TOOL_NAME {
        let request = SkillSearchRequest {
            query: query_text(arguments),
            top_k: coerce_top_k(arguments.get("top_k"), DEFAULT_SEARCH_TOP_K),
        };
        return Ok(Some(tools.skill_search(request).await?));
    }
    let request = VirtualLoggingRequest {
        name,
        arguments,
        auth,
        raw_headers: call.raw_headers,
        client_ip: call.client_ip,
    };
    let log = logging.build(request).await.map_err(VirtualError::Build)?;
    let tool_name = text_field(arguments, "tool_name").unwrap_or_default();
    let tool_arguments = stored_object(arguments.get("arguments"));
    let request = VirtualToolCall {
        tool_name,
        arguments: &tool_arguments,
        logging: Some(log.as_ref()),
    };
    Ok(Some(tools.tool_call(request).await?))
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
fn tool_search_enabled(auth: Option<&UserAPIKeyAuth>) -> bool {
    let Some(auth) = auth else {
        return false;
    };
    match McpAuth::from_auth(auth) {
        Ok(record) => record
            .object_permission
            .and_then(|permission| permission.mcp_tool_search_enabled)
            .unwrap_or(false),
        Err(_error) => false,
    }
}

// LiteLLM's coerce_top_k: int(value), falling back to the default on anything int() rejects
fn coerce_top_k(value: Option<&Json>, default: i64) -> i64 {
    match value {
        Some(Json::Bool(flag)) => i64::from(u8::from(*flag)),
        Some(Json::Number(number)) => number.as_i64().unwrap_or(default),
        Some(Json::Text(text)) => text.trim().parse().unwrap_or(default),
        Some(Json::Null | Json::List(_) | Json::Object(_)) | None => default,
    }
}

fn query_text(arguments: &ToolArguments) -> &str {
    text_field(arguments, "query").unwrap_or_default()
}

fn text_field<'call>(arguments: &'call ToolArguments, field: &str) -> Option<&'call str> {
    match arguments.get(field) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn stored_map(arguments: &ToolArguments) -> BTreeMap<String, StoredJson> {
    arguments
        .iter()
        .map(|(key, value)| (key.clone(), stored_json(value)))
        .collect()
}

fn stored_object(value: Option<&Json>) -> BTreeMap<String, StoredJson> {
    match value {
        Some(Json::Object(fields)) => stored_map(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => BTreeMap::new(),
    }
}

fn stored_json(value: &Json) -> StoredJson {
    match value {
        Json::Null => StoredJson::Null,
        Json::Bool(flag) => StoredJson::Bool(*flag),
        Json::Number(number) => StoredJson::Number(number.clone()),
        Json::Text(text) => StoredJson::String(text.clone()),
        Json::List(items) => StoredJson::Array(items.iter().map(stored_json).collect()),
        Json::Object(fields) => StoredJson::Object(stored_map(fields)),
    }
}

fn proxy_request_data(name: &str, arguments: Option<&ToolArguments>) -> RequestData {
    let mut data = RequestData::new();
    data.insert("name".to_owned(), Json::Text(name.to_owned()));
    let value = match arguments {
        Some(map) => Json::Object(map.clone()),
        None => Json::Null,
    };
    data.insert("arguments".to_owned(), value);
    data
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
