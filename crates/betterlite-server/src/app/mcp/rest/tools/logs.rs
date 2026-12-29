mod tests;
use super::Ports;
use super::pre_call::SECRET_FIELDS;
use crate::api::mcp_rest_tool_execution::ports::{CallLog, ToolCallLogs, ToolCallMetadata};
use crate::app::inference::failure_logging::{FailureExit, HookStep, hook_step};
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::{guardrail_params::opaque::OpaqueParams, settings::JsonValue};
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_logging::logging_failure::FailureReport;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::events::{LoggingEvent, has_run_logging};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::mcp_tool_hook::dispatch::async_post_mcp_tool_call_hook;
use betterlite_logging::mcp_tool_hook::types::McpToolResult;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_mcp::mcp::ops_execution::logging::{CallRecord, LogError, ToolCallLog};
use betterlite_server_mcp::mcp::ops_execution::types::StandardLoggingMcpToolCall;
use betterlite_server_mcp::mcp::ops_execution::types::{
    CallFailure, RequestData, sanitized_request_data,
};
use betterlite_server_mcp::mcp::tool_precheck::records::{
    GuardrailLogWriter, RecordError, RequestLogger,
};
use chrono::{DateTime, FixedOffset};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::OnceCell;

type Time = DateTime<FixedOffset>;

struct Log {
    server: Arc<ServerState>,
    pending: Arc<Mutex<Option<LoggingState>>>,
    data: RequestData,
    failed: OnceCell<Arc<Mutex<LoggingState>>>,
}
pub(super) fn callback_data(data: &RequestData) -> RequestData {
    let mut safe = sanitized_request_data(data);
    safe.shift_remove(SECRET_FIELDS);
    safe
}

fn call_handle(ports: &Ports, state: Option<LoggingState>, data: &RequestData) -> Box<dyn CallLog> {
    Box::new(Log {
        server: Arc::clone(&ports.state),
        pending: Arc::new(Mutex::new(state)),
        data: callback_data(data),
        failed: OnceCell::new(),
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
    fn request_logger(&self) -> Option<Arc<dyn RequestLogger>> {
        Some(Arc::new(Evaluations(Arc::clone(&self.pending))))
    }

    fn set_tool_metadata(&self, metadata: &StandardLoggingMcpToolCall, model: &str) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = pending.as_mut()
            && let Ok(value) = convert(metadata)
        {
            model.clone_into(&mut state.model);
            state
                .model_call_details
                .insert("model".to_owned(), Json::Text(model.to_owned()));
            state
                .model_call_details
                .insert("mcp_tool_call_metadata".to_owned(), value);
        }
    }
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
        let pending = self.pending.lock();
        let Some(mut state) = pending.unwrap_or_else(PoisonError::into_inner).take() else {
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
        let pending = self.pending.lock();
        let Some(state) = pending.unwrap_or_else(PoisonError::into_inner).take() else {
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
                let failed = self.failed.get_or_init(|| async { handle }).await;
                exit.log_call(failed, report).await;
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
            let exit = FailureExit::for_server(&self.server).ok()?;
            Some(exit.logging(state))
        });
        let _exception = hook_step(&self.server.shared.proxy_logging, step, logging).await;
        Ok(())
    }
}

struct Evaluations(Arc<Mutex<Option<LoggingState>>>);

fn writer(state: &LoggingState) -> Result<GuardrailLogWriter, RecordError> {
    let params = |values: &RequestData| {
        serde_json::to_value(values)
            .and_then(serde_json::from_value::<OpaqueParams>)
            .map(|params| Some(params.0))
            .map_err(RecordError::Target)
    };
    let model = if let Some(Json::Object(values)) = state.model_call_details.get("litellm_params") {
        values
    } else {
        &state.litellm_params
    };
    Ok(GuardrailLogWriter {
        target: Mutex::new(GuardrailLogTarget {
            litellm_params: params(&state.litellm_params)?,
            model_call_params: params(model)?,
        }),
    })
}
impl RequestLogger for Evaluations {
    fn data(&self) -> Result<JsonValue, RecordError> {
        let pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = pending.as_ref() else {
            return Ok(JsonValue::Null);
        };
        writer(state)?.data()
    }
    fn sync_records(&self, data: &Object) -> Result<(), RecordError> {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = pending.as_mut() else {
            return Ok(());
        };
        let records = writer(state)?;
        records.sync_records(data)?;
        let target = records.snapshot();
        if let Some(params) = target.litellm_params {
            state.litellm_params = serde_json::to_value(params)
                .and_then(serde_json::from_value)
                .map_err(RecordError::Target)?;
        }
        let model = serde_json::to_value(target.model_call_params)
            .and_then(serde_json::from_value)
            .map_err(RecordError::Target)?;
        state
            .model_call_details
            .insert("litellm_params".to_owned(), model);
        Ok(())
    }
}
