use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use betterlite_core::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use betterlite_core::api::responses_mcp_results::McpToolResult;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::Input;

#[derive(Serialize)]
pub(super) struct Effect {
    server_name: String,
    name: String,
    arguments: BTreeMap<String, Json>,
}

#[derive(Serialize)]
pub(super) struct Output {
    pub(super) effects: Vec<Effect>,
    pub(super) tool_results: Vec<McpToolResult>,
}

pub(super) struct Script<'input> {
    pub(super) input: &'input Input,
    pub(super) effects: Mutex<Vec<Effect>>,
}

#[async_trait]
impl McpToolExecution for Script<'_> {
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
        self.effects
            .lock()
            .map_err(|_source| ExecuteError::Logging)?
            .push(Effect {
                server_name: call.server_name.to_owned(),
                name: call.name.to_owned(),
                arguments: call.arguments.clone(),
            });
        match self.input.status {
            Some(status) => Err(ExecuteError::Http { status }),
            None => Ok(self.input.response.clone()),
        }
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
impl ExecutionLog for Script<'_> {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }
    fn new_call_id(&self) -> String {
        "oracle-call".to_owned()
    }
    async fn initialize(
        &self,
        _request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        Ok(None)
    }
}
