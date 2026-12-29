use super::hooks::{log_error, rejected};
use super::{McpLlmTools, Ports, execution::transport};
use crate::{
    api::mcp_rest_tool_execution::ports::{CallLog, ToolCallLogs as _},
    app::inference::success_logging::{FullReply, SuccessExit},
};
use crate::{api::responses_read_routes::processor::ServerProcessor, state::ServerState};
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
        env::PrePostEnv,
        post_call::{PostCall, post_call},
        pre_call::{PreCall, pre_call},
    },
    logging_state::{
        LoggingState,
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
    result::Result as StdResult,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::OnceCell;
use uuid::Uuid;

type Time = DateTime<Utc>;
type Result<T> = StdResult<T, ExecuteError>;

async fn record(log: &dyn CallLog, event: CallRecord<'_>, start: Time, end: Time) -> Result<()> {
    log.logging()
        .record(event, start.fixed_offset(), end.fixed_offset())
        .await
        .map_err(log_error)
}

pub(crate) fn state(
    server: &ServerState,
    data: &RequestData,
    start: Time,
    id: fn() -> Uuid,
) -> Result<LoggingState> {
    let init = serde_json::from_value(serde_json::json!({
        "model":data.get("model"),"call_type":data.get("call_type"),"stream":data.get("stream"),
        "litellm_call_id":data.get("litellm_call_id"),"litellm_trace_id":data.get("litellm_trace_id"),
        "function_id":id().to_string(),"start_time":start,"litellm_params":data,"kwargs":data
    })).map_err(|source| ExecuteError::Metadata { source })?;
    let setup = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    let mut active = LoggingState::new(
        init,
        setup,
        &server.executor.redactor,
        || id().to_string(),
        || Duration::ZERO,
    )
    .map_err(|error| {
        tracing::warn!(%error);
        ExecuteError::Logging
    })?;
    let details = &mut active.model_call_details;
    details.extend(data.clone());
    details.insert("start_time".to_owned(), Json::Text(start.to_rfc3339()));
    Ok(active)
}

pub(super) struct Active {
    ports: Ports,
    pending: Arc<Mutex<Option<LoggingState>>>,
    now: fn() -> Time,
    completed: OnceCell<Box<dyn CallLog>>,
    writer: Arc<GuardrailLogWriter>,
}
impl Active {
    fn env(&self) -> PrePostEnv<'_> {
        PrePostEnv {
            now: (self.now)().fixed_offset(),
            ..ServerProcessor::env(&self.ports.state.executor.redactor)
        }
    }
}

pub(super) fn initialize<A>(adapter: &McpLlmTools<A>, request: &LogRequest) -> Result<Active> {
    let ports = adapter.services().map_err(transport)?;
    let start = request.start.ok_or(ExecuteError::Logging)?;
    let log = state(&ports.state, &request.data, start, adapter.id)?;
    let writer = Arc::clone(&adapter.writer);
    let mut target = writer.target.lock().unwrap_or_else(PoisonError::into_inner);
    let params = convert(&log.litellm_params).map_err(rejected)?;
    target.litellm_params = Some(params);
    target.model_call_params = target.litellm_params.clone();
    drop(target);
    let pending = Arc::clone(&adapter.pending);
    *pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(log);
    Ok(Active {
        ports,
        pending,
        now: adapter.now,
        completed: OnceCell::new(),
        writer,
    })
}

#[async_trait]
impl ToolLog for Active {
    fn model_call_details(&self) -> RequestData {
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(log) = pending.as_ref() else {
            return RequestData::new();
        };
        log.model_call_details.clone()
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
    async fn pre_call(&self, request: &LogRequest) -> Result<()> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let log = pending.as_mut().ok_or(ExecuteError::Logging)?;
        let input = request.data.get("input").ok_or(ExecuteError::Logging)?;
        let call = PreCall {
            input: input.clone(),
            model: Some(log.model.clone()),
            additional_args: AdditionalArgs::default(),
        };
        pre_call(log, &call, &self.env()).map_err(|_| ExecuteError::Logging)?;
        Ok(())
    }
    async fn post_call(&self, result: &CallToolResult) -> Result<()> {
        let pending = self.pending.lock();
        let mut log = pending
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
        start: Time,
        end: Time,
    ) -> Result<CallToolResult> {
        let log = self.completed.get().ok_or(ExecuteError::Logging)?;
        log.logging()
            .post_mcp_tool_call_hook(result, start.fixed_offset(), end.fixed_offset())
            .await
            .map_err(log_error)
    }
    async fn success(&self, result: &CallToolResult, start: Time, end: Time) -> Result<()> {
        let log = self.completed.get().ok_or(ExecuteError::Logging)?;
        record(log.as_ref(), CallRecord::Success(result), start, end).await
    }
}

fn listing(data: &Listing<'_>) -> Result<RequestData> {
    let mut fields = data.principal_metadata.clone();
    let metadata = fields
        .entry("metadata".to_owned())
        .or_insert_with(|| Json::Object(RequestData::new()));
    if let Json::Object(values) = metadata {
        let mut spend: RequestData =
            convert(&serde_json::json!({"mcp_operation":data.operation,"source":data.source}))
                .map_err(rejected)?;
        if let Some(servers) = data.requested_servers {
            let names = convert(&servers).map_err(rejected)?;
            spend.insert("requested_mcp_servers".to_owned(), names);
        }
        let listing = serde_json::json!({
            "headers":data.headers,"tags":data.tags,"spend_logs_metadata":spend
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
    async fn start(&self, data: Listing<'_>) -> Result<LoggingState> {
        state(&self.state, &listing(&data)?, data.started_at, self.mcp.id)
    }
    async fn success(&self, mut log: LoggingState, counts: Counts<'_>) -> Result<()> {
        let outcome = serde_json::json!({
            "allowed_server_count":counts.allowed_server_count,
            "tool_count_total":counts.tool_count_total,
            "per_server_tool_counts":counts.per_server_tool_counts,
            "per_server_list_outcomes":counts.per_server_list_outcomes
        });
        let Some(Json::Object(metadata)) = log.litellm_params.get_mut("metadata") else {
            return Err(ExecuteError::Logging);
        };
        let Some(Json::Object(spend)) = metadata.get_mut("spend_logs_metadata") else {
            return Err(ExecuteError::Logging);
        };
        spend.extend(convert::<_, RequestData>(&outcome).map_err(rejected)?);
        log.model_call_details.extend(log.litellm_params.clone());
        let result = SuccessResult::Typed(convert(&counts.tools).map_err(rejected)?);
        let exit = SuccessExit::for_server(&self.state).map_err(|_| ExecuteError::Logging)?;
        let answered_at = counts.ended_at.fixed_offset();
        exit.log_full_reply(
            &Arc::new(Mutex::new(log)),
            FullReply {
                result,
                answered_at,
            },
        );
        Ok(())
    }
    async fn failure<P>(
        &self,
        data: Listing<'_>,
        error: &OperationsError<P>,
        route: &'static str,
    ) -> Result<()>
    where
        P: Error + Send + Sync + 'static,
    {
        let auth = data.auth.ok_or(ExecuteError::Logging)?;
        let fields = listing(&data)?;
        let active = state(&self.state, &fields, data.started_at, self.mcp.id)?;
        let log = self.call_log(active, &fields);
        let failure = CallFailure::new("MCPError", &error.to_string(), "");
        let event = CallRecord::Failure(&failure);
        record(log.as_ref(), event, data.started_at, (self.mcp.now)()).await?;
        log.logging()
            .post_call_failure(&failure, &fields, auth, route)
            .await
            .map_err(log_error)
    }
}
