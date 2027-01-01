use crate::mcp::tool_precheck::records::RequestLogger;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock};
use chrono::{DateTime, FixedOffset};
use std::sync::Arc;

use crate::mcp::ops_execution::types::{
    CallFailure, RequestData, StandardLoggingMcpToolCall, sanitized_request_data,
};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

pub const MCP_CALL_TOOL_ROUTE: &str = "/mcp/call_tool";
const RESULT_ERROR_FALLBACK: &str = "MCP tool call returned isError=true";

#[derive(Clone, Debug, thiserror::Error)]
pub enum LogError {
    #[error(transparent)]
    Guardrail(#[from] ProxyHookError),
    #[error("the MCP tool call was cancelled")]
    Cancelled,
    #[error("{0}")]
    Failed(String),
}

// The row LiteLLM writes after a tool call: success_logging or failure_handler
pub enum CallRecord<'record> {
    Success(&'record CallToolResult),
    Failure(&'record CallFailure),
}

// The call's start and end, in the offset the caller read them with
#[derive(Clone, Copy)]
pub struct LogWindow {
    pub start: DateTime<FixedOffset>,
    pub end: DateTime<FixedOffset>,
}

// LiteLLM's litellm_logging_obj as these functions use it; every method defaults to a no-op handle
#[async_trait]
pub trait ToolCallLog: Send + Sync {
    fn request_logger(&self) -> Option<Arc<dyn RequestLogger>> {
        None
    }

    fn suppress_completed_success(&self) {}

    fn set_tool_metadata(&self, _metadata: &StandardLoggingMcpToolCall, _model: &str) {}

    fn call_details(&self) -> Option<&RequestData> {
        None
    }

    async fn post_mcp_tool_call_hook(
        &self,
        result: CallToolResult,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Result<CallToolResult, LogError> {
        Ok(result)
    }

    async fn record(
        &self,
        _record: CallRecord<'_>,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Result<(), LogError> {
        Ok(())
    }

    async fn post_call_failure(
        &self,
        _failure: &CallFailure,
        _request_data: &RequestData,
        _auth: &UserAPIKeyAuth,
        _route: &str,
    ) -> Result<(), LogError> {
        Ok(())
    }
}

// LiteLLM's _fire_mcp_tool_call_logging: rewrite, then log success or a failure row, returning what the client gets
pub async fn fire_mcp_tool_call_logging(
    log: &dyn ToolCallLog,
    result: CallToolResult,
    window: LogWindow,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) -> Result<CallToolResult, LogError> {
    let original = result.clone();
    let response = match log
        .post_mcp_tool_call_hook(result, window.start, window.end)
        .await
    {
        Ok(rewritten) => rewritten,
        Err(error) if matches!(error, LogError::Guardrail(_) | LogError::Cancelled) => {
            return Err(error);
        }
        Err(error) => {
            tracing::warn!(%error, "the MCP post-call logging hook failed");
            original
        }
    };
    let Some(message) = result_error_message(&response) else {
        warn_logging(
            log.record(CallRecord::Success(&response), window.start, window.end)
                .await,
        );
        return Ok(response);
    };
    log.suppress_completed_success();
    let failure = CallFailure::new("MCPToolResultError", &message, "");
    warn_logging(
        log.record(CallRecord::Failure(&failure), window.start, window.end)
            .await,
    );
    let Some(key_auth) = auth else {
        return Ok(response);
    };
    let sanitized = sanitized_request_data(request_data);
    warn_logging(
        log.post_call_failure(&failure, &sanitized, key_auth, MCP_CALL_TOOL_ROUTE)
            .await,
    );
    Ok(response)
}

// LiteLLM's fire_mcp_tool_call_failure_logging: the failure row first, then the failure hooks unless the caller must reauth
pub async fn fire_failure_logging(
    log: &dyn ToolCallLog,
    failure: &CallFailure,
    window: LogWindow,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) {
    warn_logging(
        log.record(CallRecord::Failure(failure), window.start, window.end)
            .await,
    );
    if failure.error_type == "MCPUpstreamAuthError" {
        return;
    }
    let Some(key_auth) = auth else {
        return;
    };
    let sanitized = sanitized_request_data(request_data);
    warn_logging(
        log.post_call_failure(failure, &sanitized, key_auth, MCP_CALL_TOOL_ROUTE)
            .await,
    );
}

// A logging failure never changes the result; LiteLLM's callers are expected to keep serving the tool result
fn warn_logging(result: Result<(), LogError>) {
    if let Err(error) = result {
        tracing::warn!(%error, "MCP tool call logging failed");
    }
}

// LiteLLM's extract_mcp_tool_result_error_message: the first text of an isError result, or a fixed fallback
#[must_use]
pub fn result_error_message(result: &CallToolResult) -> Option<String> {
    if !result.is_error {
        return None;
    }
    for block in &result.content {
        if let ContentBlock::Text(text) = block
            && !text.text.is_empty()
        {
            return Some(text.text.clone());
        }
    }
    Some(RESULT_ERROR_FALLBACK.to_owned())
}
