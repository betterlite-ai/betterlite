#![cfg(test)]

use std::future::pending;

use super::super::error::ChatMcpError;
use super::super::records::{ChatMcpLoopResult, CompletionTransport};
use super::support::{Fixture, ReplyMode, chunk, completion};
use crate::api::chat_mcp_plans::records::InitialCall;
use crate::api::request_destination::RequestData;
use crate::api::responses_mcp_execute::McpToolExecution;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use crate::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use async_trait::async_trait;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_openai::chat::execution::ChatError;
use betterlite_prompts::arguments::json::Json;
use chrono::{DateTime, Utc};
use futures_util::{StreamExt as _, stream};

#[async_trait]
impl CompletionTransport for Fixture {
    async fn complete(
        &self,
        call: &InitialCall,
    ) -> Result<ChatMcpLoopResult<'static>, ChatMcpError> {
        self.effects.lock().unwrap().push("followup");
        self.calls.lock().unwrap().push(call.clone());
        match self.reply {
            ReplyMode::UsageStream => return Ok(usage_stream()),
            ReplyMode::Failure => return Err(ChatMcpError::Completion(ChatError::Timeout)),
            ReplyMode::Other => {
                return Ok(ChatMcpLoopResult::Other(Json::Text("other".to_owned())));
            }
            ReplyMode::Pending => return pending().await,
            ReplyMode::StreamError => {
                return Ok(ChatMcpLoopResult::Stream(
                    stream::iter([Err(ChatMcpError::Completion(ChatError::Timeout))]).boxed(),
                ));
            }
            ReplyMode::Normal if call.stream => {
                return Ok(ChatMcpLoopResult::Stream(
                    stream::iter([Ok(chunk(r#"{"content":"answer"}"#, Some("stop")))]).boxed(),
                ));
            }
            ReplyMode::Normal | ReplyMode::Completion => {}
        }
        let ChatMcpLoopResult::Completion(mut response) = completion(true) else {
            panic!("completion expected")
        };
        "followup".clone_into(&mut response.id);
        Ok(ChatMcpLoopResult::Completion(response))
    }
}

#[async_trait]
impl McpToolExecution for Fixture {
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
        assert_eq!(call.name, "lookup");
        assert_eq!(call.server_name, "server");
        assert_eq!(call.context.call_id.as_deref(), Some("call-id"));
        assert_eq!(call.context.trace_id.as_deref(), Some("trace"));
        assert_eq!(call.context.tags, ["tag"]);
        self.effects.lock().unwrap().push("tool");
        if self.fail_tool {
            return Err(ExecuteError::Http { status: 403 });
        }
        Ok(serde_json::from_str(r#"{"content":[{"type":"text","text":"weather"}]}"#).unwrap())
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
impl ExecutionLog for Fixture {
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

fn usage_stream() -> ChatMcpLoopResult<'static> {
    let mut usage = chunk("{}", None);
    usage.choices.clear();
    usage.usage = Some(
        serde_json::from_str(r#"{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17}"#)
            .unwrap(),
    );
    ChatMcpLoopResult::Stream(
        stream::iter([
            Ok(chunk(r#"{"content":"answer"}"#, Some("stop"))),
            Ok(usage),
        ])
        .boxed(),
    )
}
