#![cfg(test)]

use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use chrono::{DateTime, Utc};

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_destination::RequestData;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use crate::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use crate::api::responses_mcp_execute::{McpToolExecution, ResponsesMcpExecute};

struct Ports;
#[async_trait]
impl McpToolExecution for Ports {
    async fn get_mcp_server_by_name(&self, _name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(None)
    }
    async fn get_server_from_tool_name(
        &self,
        _name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(None)
    }
    async fn resolve_display_name(
        &self,
        name: &str,
        _server: &MCPServer,
    ) -> Result<String, ExecuteError> {
        Ok(name.to_owned())
    }
    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        assert_eq!(call.name, "weather");
        assert_eq!(call.context.tags, ["tag"]);
        Ok(serde_json::from_str(r#"{"content":[{"type":"text","text":"native"}]}"#).unwrap())
    }
    async fn post_mcp_call_hook(
        &self,
        _data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError> {
        Ok(response)
    }
    async fn post_call_failure_hook(
        &self,
        _call: &LogRequest,
        _context: &CallContext,
        _failure: &ExecuteError,
        _traceback_limit: i64,
    ) -> Result<(), ExecuteError> {
        Ok(())
    }
}
#[async_trait]
impl ExecutionLog for Ports {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1, 0).unwrap()
    }
    fn new_call_id(&self) -> String {
        String::from("native")
    }
    async fn initialize(
        &self,
        _request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        Ok(None)
    }
}

pub(super) fn executor() -> ResponsesMcpExecute<'static> {
    ResponsesMcpExecute {
        port: &Ports,
        logging: &Ports,
        settings: Settings::default(),
        limits: ApiLimits::default(),
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(30),
    }
}
