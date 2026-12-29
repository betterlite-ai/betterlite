use super::{McpLlmTools, Ports, execution::transport, hooks::rejected};
use crate::{
    api::mcp_rest_tool_execution::ports::{CallLog, ToolCallLogs as _},
    app::inference::success_logging::{FullReply, SuccessExit},
};
use async_trait::async_trait;
use betterlite_core::api::{
    request_destination::RequestData,
    responses_mcp_execute::{
        error::ExecuteError,
        logging::{LogRequest, ToolLog, ToolMetadata},
    },
};
use betterlite_logging::{
    logging_pre_post::{
        args::AdditionalArgs,
        env::{DebugSettings, GlobalFlags, PrePostEnv, TracingSink},
        post_call::{PostCall, post_call},
        pre_call::{PreCall, pre_call},
    },
    logging_privacy::request::Decision,
    logging_state::{
        LoggingInit, LoggingState,
        correlation::{CorrelationContext, CorrelationSettings, CorrelationSetup},
    },
    logging_success::types::SuccessResult,
};
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    ops_execution::{logging::CallRecord, types::CallFailure},
    ops_listing::{
        error::OperationsError,
        logging::{Counts, RequestData as Listing, Sink},
    },
    tool_precheck::records::GuardrailLogWriter,
};
use chrono::{DateTime, Utc};
use std::{
    error::Error,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::Duration,
};
use uuid::Uuid;

fn state(
    ports: &Ports,
    mut data: RequestData,
    start: DateTime<Utc>,
) -> Result<LoggingState, ExecuteError> {
    let params = Json::Object(data.clone());
    data.retain(|name, _| {
        matches!(
            name.as_str(),
            "model" | "call_type" | "litellm_call_id" | "litellm_trace_id"
        )
    });
    data.insert("litellm_params".to_owned(), params);
    data.insert("start_time".to_owned(), Json::Text(start.to_rfc3339()));
    data.insert(
        "function_id".to_owned(),
        Json::Text(Uuid::new_v4().to_string()),
    );
    let mut init: LoggingInit = convert(&data).map_err(rejected)?;
    init.kwargs.clone_from(&init.litellm_params);
    let setup = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    let mut active = LoggingState::new(
        init,
        setup,
        &ports.state.executor.redactor,
        || Uuid::new_v4().to_string(),
        || Duration::ZERO,
    )
    .map_err(|error| {
        tracing::warn!(%error);
        ExecuteError::Logging
    })?;
    active
        .model_call_details
        .extend(active.litellm_params.clone());
    Ok(active)
}

pub(super) struct Active {
    ports: Ports,
    pending: Mutex<Option<LoggingState>>,
    completed: OnceLock<Box<dyn CallLog>>,
    writer: Arc<GuardrailLogWriter>,
}
impl Active {
    fn env(&self) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.ports.state.executor.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: Utc::now().fixed_offset(),
        }
    }
}

pub(super) fn initialize<A>(
    adapter: &McpLlmTools<A>,
    request: &LogRequest,
) -> Result<Active, ExecuteError> {
    let ports = adapter.services().map_err(transport)?;
    let start = request.start.ok_or(ExecuteError::Logging)?;
    let log = state(&ports, request.data.clone(), start)?;
    let writer = Arc::clone(&adapter.writer);
    let mut target = writer.target.lock().unwrap_or_else(PoisonError::into_inner);
    let params = convert(&log.litellm_params).map_err(rejected)?;
    target.litellm_params = Some(params);
    target.model_call_params = target.litellm_params.clone();
    drop(target);
    Ok(Active {
        ports,
        pending: Mutex::new(Some(log)),
        completed: OnceLock::new(),
        writer,
    })
}

#[async_trait]
impl ToolLog for Active {
    fn model_call_details(&self) -> RequestData {
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending
            .as_ref()
            .map(|log| log.model_call_details.clone())
            .unwrap_or_default()
    }
    fn set_tool_metadata(&self, metadata: ToolMetadata) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(log) = pending.as_mut()
            && let Ok(value) = convert(&metadata)
        {
            log.model_call_details
                .insert("mcp_tool_call_metadata".to_owned(), value);
        }
    }
    async fn pre_call(&self, request: &LogRequest) -> Result<(), ExecuteError> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let log = pending.as_mut().ok_or(ExecuteError::Logging)?;
        let input = request
            .data
            .get("input")
            .cloned()
            .ok_or(ExecuteError::Logging)?;
        let call = PreCall {
            input,
            model: Some(log.model.clone()),
            additional_args: AdditionalArgs::default(),
        };
        pre_call(log, &call, &self.env()).map_err(|_| ExecuteError::Logging)?;
        Ok(())
    }
    async fn post_call(&self, result: &CallToolResult) -> Result<(), ExecuteError> {
        let mut log = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(ExecuteError::Logging)?;
        let call = PostCall {
            original_response: convert(result).map_err(rejected)?,
            input: Json::Null,
            additional_args: AdditionalArgs::default(),
        };
        post_call(&mut log, &call, &self.env());
        let target = self.writer.snapshot();
        if let Some(params) = target.model_call_params {
            log.litellm_params = convert(&params).map_err(rejected)?;
            log.model_call_details.insert(
                "litellm_params".to_owned(),
                Json::Object(log.litellm_params.clone()),
            );
        }
        let data = log.model_call_details.clone();
        self.completed
            .set(self.ports.call_log(log, &data))
            .map_err(|_| ExecuteError::Logging)
    }
    async fn post_mcp_tool_call(
        &self,
        result: CallToolResult,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<CallToolResult, ExecuteError> {
        let log = self.completed.get().ok_or(ExecuteError::Logging)?;
        log.logging()
            .post_mcp_tool_call_hook(result, start.fixed_offset(), end.fixed_offset())
            .await
            .map_err(|_| ExecuteError::Logging)
    }
    async fn success(
        &self,
        result: &CallToolResult,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<(), ExecuteError> {
        let log = self.completed.get().ok_or(ExecuteError::Logging)?;
        log.logging()
            .record(
                CallRecord::Success(result),
                start.fixed_offset(),
                end.fixed_offset(),
            )
            .await
            .map_err(|_| ExecuteError::Logging)
    }
}

fn listing(data: &Listing<'_>) -> Result<RequestData, ExecuteError> {
    let mut fields = data.principal_metadata.clone();
    let metadata = fields
        .entry("metadata".to_owned())
        .or_insert_with(|| Json::Object(RequestData::new()));
    if let Json::Object(values) = metadata {
        let listing = serde_json::json!({
            "headers":data.headers,"tags":data.tags,"list_tools_log_source":data.source,
            "requested_servers":data.requested_servers,"operation":data.operation
        });
        values.extend(convert::<_, RequestData>(&listing).map_err(rejected)?);
    }
    let params = serde_json::json!({
        "model":data.model,"call_type":data.call_type,"litellm_call_id":data.call_id.to_string(),
        "litellm_trace_id":data.trace_id,"user":data.user,
        "input":[{"role":data.input.role,"content":{"operation":data.input.operation,"requested_servers":data.input.requested_servers}}]
    });
    fields.extend(convert::<_, RequestData>(&params).map_err(rejected)?);
    Ok(fields)
}

impl Sink for &Ports {
    type State = LoggingState;
    type Error = ExecuteError;
    async fn start(&self, data: Listing<'_>) -> Result<LoggingState, ExecuteError> {
        state(self, listing(&data)?, data.started_at)
    }
    async fn success(&self, mut log: LoggingState, counts: Counts<'_>) -> Result<(), ExecuteError> {
        let outcome = serde_json::json!({
            "allowed_server_count":counts.allowed_server_count,
            "tool_count_total":counts.tool_count_total,
            "per_server_tool_counts":counts.per_server_tool_counts,
            "per_server_list_outcomes":counts.per_server_list_outcomes
        });
        log.model_call_details.insert(
            "mcp_list_tools_metadata".to_owned(),
            convert(&outcome).map_err(rejected)?,
        );
        let result = SuccessResult::Typed(convert(&counts.tools).map_err(rejected)?);
        let exit = SuccessExit::for_server(&self.state).map_err(|_| ExecuteError::Logging)?;
        exit.log_full_reply(
            &Arc::new(Mutex::new(log)),
            FullReply {
                result,
                answered_at: counts.ended_at.fixed_offset(),
            },
        );
        Ok(())
    }
    async fn failure<P: Error + Send + Sync + 'static>(
        &self,
        data: Listing<'_>,
        error: &OperationsError<P>,
        route: &'static str,
    ) -> Result<(), ExecuteError> {
        let auth = data.auth.ok_or(ExecuteError::Logging)?;
        let fields = listing(&data)?;
        let log = self.call_log(state(self, fields.clone(), data.started_at)?, &fields);
        let failure = CallFailure::new("MCPError", &error.to_string(), "");
        log.logging()
            .record(
                CallRecord::Failure(&failure),
                data.started_at.fixed_offset(),
                Utc::now().fixed_offset(),
            )
            .await
            .map_err(|_| ExecuteError::Logging)?;
        log.logging()
            .post_call_failure(&failure, &fields, auth, route)
            .await
            .map_err(|_| ExecuteError::Logging)
    }
}
