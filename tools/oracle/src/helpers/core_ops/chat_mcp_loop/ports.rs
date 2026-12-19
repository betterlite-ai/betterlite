use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::{ChatMcpLoopResult, CompletionTransport};
use betterlite_core::api::chat_mcp_plans::records::InitialCall;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use betterlite_core::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt as _, stream};
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::writer::MutexGuardWriter;

use super::Input;

pub(super) struct Captured(pub(super) Arc<Mutex<Vec<u8>>>);

impl<'writer> MakeWriter<'writer> for Captured {
    type Writer = MutexGuardWriter<'writer, Vec<u8>>;

    fn make_writer(&'writer self) -> Self::Writer {
        self.0.make_writer()
    }
}

pub(super) struct Script<'input> {
    pub(super) input: &'input Input,
    pub(super) effects: Arc<Mutex<Vec<String>>>,
    pub(super) requests: Mutex<Vec<InitialCall>>,
}

pub(super) fn initial_stream(script: &Script<'_>) -> ChatMcpLoopResult<'static> {
    let state = (
        script.input.chunks.clone().into_iter(),
        Arc::clone(&script.effects),
    );
    ChatMcpLoopResult::Stream(
        stream::unfold(state, |(mut chunks, effects)| async move {
            let Some(chunk) = chunks.next() else {
                let logged = effects
                    .lock()
                    .map(|mut records| records.push("drained".to_owned()))
                    .map_err(|_source| ChatMcpError::Execute(ExecuteError::Logging));
                return logged.err().map(|error| (Err(error), (chunks, effects)));
            };
            Some((Ok(chunk), (chunks, effects)))
        })
        .boxed(),
    )
}

#[async_trait]
impl CompletionTransport for Script<'_> {
    async fn complete(
        &self,
        call: &InitialCall,
    ) -> Result<ChatMcpLoopResult<'static>, ChatMcpError> {
        self.effects
            .lock()
            .map_err(|_source| ExecuteError::Logging)?
            .push("followup".to_owned());
        self.requests
            .lock()
            .map_err(|_source| ExecuteError::Logging)?
            .push(call.clone());
        if self.input.followup_stream {
            Ok(ChatMcpLoopResult::Stream(
                stream::iter(self.input.followup_chunks.clone().into_iter().map(Ok)).boxed(),
            ))
        } else {
            Ok(ChatMcpLoopResult::Completion(Box::new(
                self.input.followup.clone(),
            )))
        }
    }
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
    async fn call_tool(&self, _call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        self.effects
            .lock()
            .map_err(|_source| ExecuteError::Logging)?
            .push("tool".to_owned());
        Ok(self.input.tool_response.clone())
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
        "execution".to_owned()
    }
    async fn initialize(
        &self,
        _request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        Ok(None)
    }
}
