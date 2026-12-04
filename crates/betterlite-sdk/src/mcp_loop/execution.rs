use std::convert::Infallible;
use std::future::{Future, ready};
use std::io;

use async_trait::async_trait;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use betterlite_core::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use betterlite_mcp::client::tools::calling::{CallToolOptions, call_tool};
use betterlite_mcp::client::tools::progress::ProgressHost;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::rest_access::headers::server_auth_header;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::tool_calls::CallRequest;
use betterlite_prompts::arguments::json::Object;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::service::McpService;

// The chat loop forwards no progress to a caller, so the MCP client's progress host ignores it.
pub(crate) struct NoProgress;

impl ProgressHost for NoProgress {
    type Error = Infallible;

    fn report(
        &self,
        _progress: f64,
        _total: Option<f64>,
    ) -> impl Future<Output = Result<(), Infallible>> + Send {
        ready(Ok(()))
    }
}

#[async_trait]
impl McpToolExecution for McpService {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(self.find(name).map(|server| server.record.clone()))
    }

    async fn get_server_from_tool_name(
        &self,
        name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(self
            .from_tool_name(name)
            .map(|server| server.record.clone()))
    }

    async fn resolve_display_name(
        &self,
        name: &str,
        _server: &MCPServer,
    ) -> Result<String, ExecuteError> {
        Ok(name.to_owned())
    }

    // MCPClient.call_tool with raise_on_error=False: a failing call becomes its own error text result.
    async fn call_tool(&self, call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        let server = self
            .find(call.server_name)
            .ok_or(ExecuteError::UnofferedTool)?;
        let shared = call
            .headers
            .auth_header
            .as_ref()
            .map(|value| value.expose_secret().as_str());
        let auth = server_auth_header(
            &server.record,
            call.headers.server_auth_headers.as_ref(),
            shared,
        );
        let mut client = self.session(server, auth, call.headers.raw_headers.as_ref());
        let request = call_request(call)?;
        let result = call_tool(
            &mut client,
            &request,
            None::<&NoProgress>,
            CallToolOptions {
                raise_on_error: false,
                allow_input_required: false,
            },
        )
        .await
        .map_err(|error| ExecuteError::Transport {
            source: io::Error::other(error),
        })?;
        match result {
            ToolCallResult::Complete(response) => Ok(response),
            // The loop never offers input-required flows, so a server asking for one is a failed call.
            ToolCallResult::InputRequired(_) => Err(ExecuteError::Transport {
                source: io::Error::other(
                    "the MCP server requires more input before it runs this tool",
                ),
            }),
        }
    }

    // The session does not run the proxy's MCP hooks, so the call result passes through unchanged.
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
impl ExecutionLog for McpService {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp((self.clock)(), 0).unwrap_or_default()
    }

    fn new_call_id(&self) -> String {
        Uuid::new_v4().to_string()
    }

    // The session writes no MCP spend logs, so there is no per-call logger to hand back.
    async fn initialize(
        &self,
        _request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        Ok(None)
    }
}

fn call_request(call: &ToolRequest<'_>) -> Result<CallRequest, ExecuteError> {
    let encoded =
        serde_json::to_value(call.arguments).map_err(|_error| ExecuteError::ArgumentType)?;
    let arguments: Object =
        serde_json::from_value(encoded).map_err(|_error| ExecuteError::ArgumentType)?;
    Ok(CallRequest {
        name: call.name.to_owned(),
        arguments: Some(arguments),
    })
}
