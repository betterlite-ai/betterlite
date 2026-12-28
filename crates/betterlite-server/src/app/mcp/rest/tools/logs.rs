mod tests;
use super::Ports;
use super::pre_call::SECRET_FIELDS;
use crate::api::mcp_rest_tool_execution::ports::{CallLog, ToolCallLogs, ToolCallMetadata};
use crate::app::inference::failure_logging::{FailureExit, HookStep, hook_step};
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::events::{LoggingEvent, has_run_logging};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::mcp_tool_hook::dispatch::async_post_mcp_tool_call_hook;
use betterlite_logging::mcp_tool_hook::types::McpToolResult;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_mcp::mcp::ops_execution::logging::{CallRecord, LogError, ToolCallLog};
use betterlite_server_mcp::mcp::ops_execution::types::{
    CallFailure, RequestData, sanitized_request_data,
};
use chrono::{DateTime, FixedOffset};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

type Time = DateTime<FixedOffset>;

struct Log {
    server: Arc<ServerState>,
    pending: Mutex<Option<LoggingState>>,
    data: RequestData,
    failed: OnceLock<Arc<Mutex<LoggingState>>>,
}
impl Log {
    fn take_pending(&self) -> Option<LoggingState> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}
pub(super) fn callback_data(data: &RequestData) -> RequestData {
    let mut safe = sanitized_request_data(data);
    safe.shift_remove(SECRET_FIELDS);
    safe
}

fn call_handle(ports: &Ports, state: Option<LoggingState>, data: &RequestData) -> Box<dyn CallLog> {
    Box::new(Log {
        server: Arc::clone(&ports.state),
        pending: Mutex::new(state),
        data: callback_data(data),
        failed: OnceLock::new(),
    })
}
impl ToolCallLogs for Ports {
    fn call_log(&self, logging: LoggingState, data: &RequestData) -> Box<dyn CallLog> {
        call_handle(self, Some(logging), data)
    }
    fn failure_log(&self, data: &RequestData) -> Box<dyn CallLog> {
        call_handle(self, None, data)
    }
}
impl CallLog for Log {
    fn logging(&self) -> &dyn ToolCallLog {
        self
    }
    fn stamp_tool_metadata(&self, metadata: &ToolCallMetadata) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = pending.as_mut()
            && let Ok(value) = convert(metadata)
        {
            state
                .model_call_details
                .insert("mcp_tool_call_metadata".to_owned(), value);
        }
    }
}
#[async_trait]
impl ToolCallLog for Log {
    fn call_details(&self) -> Option<&RequestData> {
        Some(&self.data)
    }
    fn suppress_completed_success(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = pending.as_mut() {
            for event in [LoggingEvent::SyncSuccess, LoggingEvent::AsyncSuccess] {
                has_run_logging(state, event);
            }
        }
    }
    async fn post_mcp_tool_call_hook(
        &self,
        mut result: CallToolResult,
        start: Time,
        end: Time,
    ) -> Result<CallToolResult, LogError> {
        let input = McpToolResult {
            content: convert(&result.content)?,
            structured_content: convert(&result.structured_content)?,
            is_error: result.is_error,
        };
        let pending = self.take_pending();
        let Some(mut state) = pending else {
            return Ok(result);
        };
        let callbacks = &self.server.shared.callbacks;
        let rewritten =
            async_post_mcp_tool_call_hook(&mut state, callbacks, input, start, end).await;
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        result.content = convert(&rewritten.content)?;
        result.structured_content = convert(&rewritten.structured_content)?;
        result.is_error = rewritten.is_error;
        Ok(result)
    }
    async fn record(&self, record: CallRecord<'_>, start: Time, end: Time) -> Result<(), LogError> {
        let pending = self.take_pending();
        let Some(state) = pending else {
            return Ok(());
        };
        let handle = Arc::new(Mutex::new(state));
        match record {
            CallRecord::Success(result) => {
                let exit = SuccessExit::for_server(&self.server)
                    .map_err(|error| LogError::Failed(error.to_string()))?;
                let typed = SuccessResult::Typed(convert(result)?);
                let reply = FullReply {
                    result: typed,
                    answered_at: end,
                };
                exit.log_full_reply(&handle, reply);
            }
            CallRecord::Failure(failure) => {
                let exit = FailureExit::for_server(&self.server)
                    .map_err(|error| LogError::Failed(error.to_string()))?;
                let facts = failure_facts(&failure.error_type, failure.message.clone(), None);
                let report = FailureReport {
                    exception: Arc::new(facts),
                    traceback: failure.traceback.clone(),
                    start_time: Some(start),
                    end_time: Some(end),
                };
                exit.log_call(self.failed.get_or_init(|| handle), report)
                    .await;
            }
        }
        Ok(())
    }
    async fn post_call_failure(
        &self,
        failure: &CallFailure,
        request: &RequestData,
        auth: &UserAPIKeyAuth,
        route: &str,
    ) -> Result<(), LogError> {
        let step = HookStep {
            data: &convert(&callback_data(request))?,
            error: &ProxyHookError::Other(failure.message.clone()),
            key: auth,
            route: Some(route),
        };
        let logging = self.failed.get().and_then(|state| {
            FailureExit::for_server(&self.server)
                .ok()
                .map(|exit| exit.logging(state))
        });
        let _exception = hook_step(&self.server.shared.proxy_logging, step, logging).await;
        Ok(())
    }
}
