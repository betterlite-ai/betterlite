use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_mcp::seams::MessagesMcpCalls;
use betterlite_core::api::messages_native_call::records::SKIP_MCP_KEY;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryRequest, MessagesEntryResult,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use betterlite_core::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::Input;
use super::ports::answers_to;

const CONTAINER_KEY: &str = "container";

// The typed input's recorded call view and effects, plus the scripted replies the inner call consumes.
pub(super) struct Script<'input> {
    input: &'input Input,
    replies: Mutex<VecDeque<Json>>,
    pub(super) calls: Mutex<Vec<Call>>,
    pub(super) effects: Mutex<Vec<Effect>>,
}

impl<'input> Script<'input> {
    pub(super) fn new(input: &'input Input) -> Self {
        Self {
            input,
            replies: Mutex::new(VecDeque::from(input.replies.clone())),
            calls: Mutex::new(Vec::new()),
            effects: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MessagesMcpCalls for Script<'_> {
    async fn call(
        &self,
        request: MessagesEntryRequest,
    ) -> Result<MessagesEntryResult, MessagesExecuteError> {
        lock(&self.calls).push(Call {
            model: request.model.clone(),
            max_tokens: request.max_tokens,
            messages: request.messages.clone(),
            tools: request.tools.clone(),
            stream: request.stream,
            temperature: request.temperature.clone(),
            metadata: request.metadata.clone(),
            stop_sequences: request.stop_sequences.clone(),
            system: request.system.clone(),
            thinking: request.thinking.clone(),
            tool_choice: request.tool_choice.clone(),
            top_k: request.top_k.clone(),
            top_p: request.top_p.clone(),
            container: request.kwargs.get(CONTAINER_KEY).cloned(),
            skip_mcp_handler: request.kwargs.get(SKIP_MCP_KEY).cloned(),
        });
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        match reply {
            Some(reply) => Ok(MessagesEntryResult::Response(reply)),
            None => Err(unscripted()),
        }
    }
}

#[async_trait]
impl McpToolExecution for Script<'_> {
    async fn get_mcp_server_by_name(&self, name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(self
            .input
            .servers
            .iter()
            .find(|server| answers_to(server, name))
            .cloned())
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
        lock(&self.effects).push(Effect {
            server_name: call.server_name.to_owned(),
            name: call.name.to_owned(),
            arguments: call.arguments.clone(),
        });
        Ok(self.input.response.clone())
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

#[derive(Clone, Serialize)]
pub(super) struct Call {
    model: String,
    max_tokens: i64,
    messages: Vec<Json>,
    tools: Option<Vec<Json>>,
    stream: Option<bool>,
    temperature: Option<Json>,
    metadata: Option<Json>,
    stop_sequences: Option<Json>,
    system: Option<Json>,
    thinking: Option<Json>,
    tool_choice: Option<Json>,
    top_k: Option<Json>,
    top_p: Option<Json>,
    container: Option<Json>,
    #[serde(rename = "_skip_mcp_handler")]
    skip_mcp_handler: Option<Json>,
}

#[derive(Clone, Serialize)]
pub(super) struct Effect {
    server_name: String,
    name: String,
    arguments: BTreeMap<String, Json>,
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => PoisonError::into_inner(poisoned),
    }
}

fn unscripted() -> MessagesExecuteError {
    MessagesExecuteError::Raised(Box::new(RaisedException {
        class: "Unscripted".to_owned(),
        message: "the case ran out of scripted replies".to_owned(),
        status: None,
        kind: None,
        param: None,
        code: None,
    }))
}
