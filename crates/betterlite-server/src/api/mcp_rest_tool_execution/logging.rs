use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::client::tools::result::CallToolResult;
use chrono::{DateTime, FixedOffset, Utc};

use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::mcp::ops_execution::logging::{
    LogWindow, fire_failure_logging, fire_mcp_tool_call_logging,
};
use crate::mcp::ops_execution::types::RequestData;

use super::failure::ToolCallFailure;
use super::ports::CallLog;

// LiteLLM's _safe_fire_mcp_tool_call_logging: a guardrail rejection or a cancel propagates, any other logging failure is swallowed
pub async fn safe_fire_mcp_tool_call_logging(
    log: Option<&dyn CallLog>,
    result: CallToolResult,
    window: LogWindow,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) -> Result<CallToolResult, ToolCallFailure> {
    let Some(handle) = log else {
        return Ok(result);
    };
    fire_mcp_tool_call_logging(handle.logging(), result, window, auth, request_data)
        .await
        .map_err(ToolCallFailure::from_log)
}

// LiteLLM's _safe_fire_mcp_tool_call_failure_logging: a logging failure never replaces the tool call's own error
pub async fn safe_fire_mcp_tool_call_failure_logging(
    log: &dyn CallLog,
    failure: &ToolCallFailure,
    window: LogWindow,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) {
    fire_failure_logging(
        log.logging(),
        &failure.call_failure(),
        window,
        auth,
        request_data,
    )
    .await;
}

// The window every log entry uses: the tracked start and the moment the entry is written
pub(super) fn window(start: DateTime<FixedOffset>) -> LogWindow {
    LogWindow {
        start,
        end: Utc::now().fixed_offset(),
    }
}

// Logs a failed step before the endpoint maps it; every failure path writes its row before replying
pub async fn logged<T>(
    log: &dyn CallLog,
    result: Result<T, ToolCallFailure>,
    start: DateTime<FixedOffset>,
    auth: Option<&UserAPIKeyAuth>,
    request_data: &RequestData,
) -> Result<T, ToolCallFailure> {
    let failure = match result {
        Ok(value) => return Ok(value),
        Err(failure) => failure,
    };
    safe_fire_mcp_tool_call_failure_logging(log, &failure, window(start), auth, request_data).await;
    Err(failure)
}

// The 200 reply of a call that finished, after the success logging hook ran
pub(super) async fn finish_call(
    log: &dyn CallLog,
    result: CallToolResult,
    tool_started: DateTime<FixedOffset>,
    auth: &UserAPIKeyAuth,
    request_data: &RequestData,
) -> Result<ToolListReply, ToolCallFailure> {
    let result = safe_fire_mcp_tool_call_logging(
        Some(log),
        result,
        window(tool_started),
        Some(auth),
        request_data,
    )
    .await?;
    Ok(ToolListReply::json(200, &result))
}
