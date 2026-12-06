use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock};
use chrono::{DateTime, FixedOffset};

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::ops_execution::types::{
    CallFailure, RequestData, StandardLoggingMcpToolCall, sanitized_request_data,
};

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

// LiteLLM's litellm_logging_obj as these functions use it; a disabled handle keeps every call a no-op
#[async_trait]
pub trait ToolCallLog: Send + Sync {
    fn suppress_completed_success(&self);
    fn set_tool_metadata(&self, metadata: &StandardLoggingMcpToolCall, model: &str);
    fn call_details(&self) -> Option<&RequestData>;
    async fn post_mcp_tool_call_hook(
        &self,
        result: CallToolResult,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Result<CallToolResult, LogError>;
    async fn success(
        &self,
        result: &CallToolResult,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Result<(), LogError>;
    async fn failure(
        &self,
        failure: &CallFailure,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Result<(), LogError>;
    async fn post_call_failure(
        &self,
        failure: &CallFailure,
        request_data: &RequestData,
        auth: &UserAPIKeyAuth,
        route: &str,
    ) -> Result<(), LogError>;
}

pub struct NoLogging;

#[async_trait]
impl ToolCallLog for NoLogging {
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

    async fn success(
        &self,
        _result: &CallToolResult,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Result<(), LogError> {
        Ok(())
    }

    async fn failure(
        &self,
        _failure: &CallFailure,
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
    start_time: DateTime<FixedOffset>,
    end_time: DateTime<FixedOffset>,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) -> Result<CallToolResult, LogError> {
    let original = result.clone();
    let result = match log
        .post_mcp_tool_call_hook(result, start_time, end_time)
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
    let Some(message) = result_error_message(&result) else {
        warn_logging(log.success(&result, start_time, end_time).await);
        return Ok(result);
    };
    log.suppress_completed_success();
    let failure = CallFailure::new("MCPToolResultError", &message, "");
    warn_logging(log.failure(&failure, start_time, end_time).await);
    let Some(auth) = auth else {
        return Ok(result);
    };
    let sanitized = sanitized_request_data(request_data);
    warn_logging(
        log.post_call_failure(&failure, &sanitized, auth, MCP_CALL_TOOL_ROUTE)
            .await,
    );
    Ok(result)
}

// LiteLLM's fire_mcp_tool_call_failure_logging: the failure row first, then the failure hooks unless the caller must reauth
pub async fn fire_mcp_tool_call_failure_logging(
    log: &dyn ToolCallLog,
    failure: &CallFailure,
    start_time: DateTime<FixedOffset>,
    end_time: DateTime<FixedOffset>,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) {
    warn_logging(log.failure(failure, start_time, end_time).await);
    if failure.error_type == "MCPUpstreamAuthError" {
        return;
    }
    let Some(auth) = auth else {
        return;
    };
    let sanitized = sanitized_request_data(request_data);
    warn_logging(
        log.post_call_failure(failure, &sanitized, auth, MCP_CALL_TOOL_ROUTE)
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
