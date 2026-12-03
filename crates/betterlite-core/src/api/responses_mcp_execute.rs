use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::decisions::Json;
use serde::Serialize;

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};
use crate::api::request_destination::RequestData;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::McpToolCall;
use crate::api::responses_parameters::mcp_headers::McpHeaders;

use self::error::ExecuteError;
use self::logging::{ExecutionLog, LogRequest};
use self::records::{CallContext, ToolRequest};

pub mod chat;
pub mod error;
mod execution;
pub mod logging;
mod metadata;
pub mod records;
mod tests;

pub struct ResponsesMcpExecuteInput<'call> {
    pub tool_server_map: &'call BTreeMap<String, String>,
    pub tool_calls: &'call [McpToolCall],
    pub headers: &'call McpHeaders,
    pub context: &'call CallContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResponsesMcpExecuteResult {
    pub tool_results: Vec<McpToolResult>,
}

#[async_trait]
pub trait McpToolExecution: Send + Sync {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>, ExecuteError>;
    async fn get_server_from_tool_name(
        &self,
        name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError>;
    async fn resolve_display_name(
        &self,
        name: &str,
        server: &MCPServer,
    ) -> Result<String, ExecuteError>;
    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError>;
    async fn post_mcp_call_hook(
        &self,
        data: &RequestData,
        context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError>;
    async fn post_call_failure_hook(
        &self,
        call: &LogRequest,
        context: &CallContext,
        failure: &ExecuteError,
        traceback_limit: i64,
    ) -> Result<(), ExecuteError>;
}

pub struct ResponsesMcpExecute<'service> {
    pub port: &'service dyn McpToolExecution,
    pub logging: &'service dyn ExecutionLog,
    pub settings: Settings,
    pub limits: ApiLimits,
    pub prefixes: PrefixPolicy,
    pub timeout: Duration,
}

// ast-grep-ignore: no-long-names
pub fn decode_responses_mcp_execute(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<BTreeMap<String, Json>, ExecuteError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    match serde_json::from_slice(bytes) {
        Ok(Json::Object(arguments)) => Ok(arguments.into_iter().collect()),
        Ok(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(ExecuteError::ArgumentType)
        }
        Err(_source) => Ok(BTreeMap::new()),
    }
}

#[must_use]
pub fn normalize_result(result: &CallToolResult) -> String {
    let mut text = Vec::new();
    let mut kinds = Vec::new();
    for block in &result.content {
        match block {
            ContentBlock::Text(content) => text.push(content.text.as_str()),
            ContentBlock::Image(_) => kinds.push("Image"),
            ContentBlock::Audio(_) => kinds.push("AudioContent"),
            ContentBlock::Resource(_) => kinds.push("EmbeddedResource"),
            ContentBlock::ResourceLink(_) => kinds.push("ResourceLink"),
        }
    }
    let mut output = text.join(" ");
    if !kinds.is_empty() {
        output = format!("{output} [Generated {}]", kinds.join(", "))
            .trim()
            .to_owned();
    }
    if output.is_empty() {
        "Tool executed successfully".to_owned()
    } else {
        output
    }
}
