use super::hooks::{log_error, rejected};
use super::{DateTime, GuardrailLogWriter, McpLlmTools, Ports, ServerState as Server, Utc, Uuid};
use super::{execution::transport, listing::spend_data};
use crate::api::mcp_rest_tool_execution::ports::{CallLog, ToolCallLogs as _};
use crate::api::responses_read_routes::processor::ServerProcessor;
use crate::app::inference::success_logging::{FullReply, SuccessExit};
use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::api::request_destination::RequestData as Data;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_execute::logging::{
    ExecutionLog, LogRequest, ToolLog, ToolMetadata,
};
use betterlite_logging::{
    logging_pre_post::{
        args::AdditionalArgs,
        env::PrePostEnv,
        post_call::{PostCall, post_call},
        pre_call::{PreCall, pre_call},
    },
    logging_state::{
        LoggingInit, LoggingState as Log,
        correlation::{CorrelationContext, CorrelationSettings, CorrelationSetup},
        types::{CallbackPolicy, DynamicCallbacks, RequestLoggingFlags},
    },
    logging_success::types::SuccessResult,
};
use betterlite_mcp::client::tools::result::CallToolResult as Output;
use betterlite_models::decisions::Json;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use betterlite_server_mcp::mcp::{
    ops_execution::{logging::CallRecord, types::CallFailure},
    ops_listing::{
        error::OperationsError,
        logging::{Counts, RequestData as Listing, Sink},
    },
};
use futures_util::FutureExt as _;
use indexmap::indexmap;
use serde::{Serialize, de::DeserializeOwned};
use std::future::{Future, ready};
use std::result::Result as StdResult;
use std::sync::{Arc, Mutex, PoisonError};
use std::{collections::BTreeMap, error::Error, fmt::Display, time::Duration};
use tokio::sync::OnceCell;

type Time = DateTime<Utc>;
pub(super) type Result<T> = StdResult<T, ExecuteError>;

async fn record(log: &dyn CallLog, event: CallRecord<'_>, start: Time, end: Time) -> Result<()> {
    log.logging()
        .record(event, start.fixed_offset(), end.fixed_offset())
        .await
        .map_err(log_error)
}

fn logging_failed<E>(error: E) -> ExecuteError
where
    E: Display,
{
    tracing::warn!(%error, "MCP logging failed");
    ExecuteError::Logging
}

pub(super) fn log_value<T, U>(value: &T) -> Result<U>
where
    T: Serialize,
    U: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|source| ExecuteError::Metadata { source })
}

pub(crate) fn state(server: &Server, data: &Data, start: Time, id: fn() -> Uuid) -> Result<Log> {
    let next = || id().to_string();
    let init = LoggingInit {
        model: log_value(&data.get("model"))?,
        call_type: log_value(&data.get("call_type"))?,
        stream: log_value(&data.get("stream"))?,
        litellm_call_id: log_value(&data.get("litellm_call_id"))?,
        litellm_trace_id: log_value(&data.get("litellm_trace_id"))?,
        start_time: start.fixed_offset(),
        function_id: next(),
        messages: None,
        kwargs: data.clone(),
        litellm_params: data.clone(),
        callback_dynamic_params: Data::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: Data::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let setup = CorrelationSetup {
        context: &mut CorrelationContext::default(),
        settings: CorrelationSettings::default(),
    };
    let redactor = &server.executor.redactor;
    let mut active =
        Log::new(init, setup, redactor, next, Duration::default).map_err(logging_failed)?;
    let details = &mut active.model_call_details;
    details.extend(data.clone());
    details.insert("start_time".to_owned(), Json::Text(start.to_rfc3339()));
    Ok(active)
}

struct Active {
    ports: Ports,
    pending: Arc<Mutex<Option<Log>>>,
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

#[async_trait]
impl<A> ExecutionLog for McpLlmTools<A> {
    fn now(&self) -> Time {
        (self.now)()
    }
    fn new_call_id(&self) -> String {
        (self.id)().to_string()
    }
    async fn initialize(&self, request: &LogRequest) -> Result<Option<Box<dyn ToolLog>>> {
        let ports = self.services().map_err(transport)?;
        let start = request.start.ok_or(ExecuteError::Logging)?;
        let log = state(&ports.state, &request.data, start, self.id)?;
        let writer = &self.writer.target;
        let mut target = writer.lock().unwrap_or_else(PoisonError::into_inner);
        let params: BTreeMap<String, GuardrailValue> =
            convert(&log.litellm_params).map_err(rejected)?;
        target.model_call_params = Some(params.clone());
        target.litellm_params = Some(params);
        drop(target);
        *self.pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(log);
        Ok(Some(Box::new(Active {
            ports,
            pending: Arc::clone(&self.pending),
            now: self.now,
            completed: OnceCell::new(),
            writer: Arc::clone(&self.writer),
        })))
    }
}
#[async_trait]
impl ToolLog for Active {
    fn model_call_details(&self) -> Data {
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending
            .as_ref()
            .map_or_else(Data::new, |log| log.model_call_details.clone())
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
        pre_call(log, &call, &self.env()).map_err(logging_failed)?;
        Ok(())
    }
    async fn post_call(&self, result: &Output) -> Result<()> {
        let lock = self.pending.lock();
        let pending = lock.unwrap_or_else(PoisonError::into_inner).take();
        let mut log = pending.ok_or(ExecuteError::Logging)?;
        let call = PostCall {
            original_response: convert(result).map_err(rejected)?,
            input: Json::Null,
            additional_args: AdditionalArgs::default(),
        };
        post_call(&mut log, &call, &self.env());
        if let Some(params) = self.writer.snapshot().model_call_params {
            log.litellm_params = convert(&params).map_err(rejected)?;
            log.model_call_details.insert(
                "litellm_params".to_owned(),
                Json::Object(log.litellm_params.clone()),
            );
        }
        let data = log.model_call_details.clone();
        self.completed
            .set(self.ports.call_log(log, &data))
            .map_err(logging_failed)
    }
    async fn post_mcp_tool_call(&self, result: Output, start: Time, end: Time) -> Result<Output> {
        let log = self.completed.get().ok_or(ExecuteError::Logging)?;
        log.logging()
            .post_mcp_tool_call_hook(result, start.fixed_offset(), end.fixed_offset())
            .await
            .map_err(log_error)
    }
    async fn success(&self, result: &Output, start: Time, end: Time) -> Result<()> {
        let log = self.completed.get().ok_or(ExecuteError::Logging)?;
        record(log.as_ref(), CallRecord::Success(result), start, end).await
    }
}

impl Sink for &Ports {
    type State = Log;
    type Error = ExecuteError;
    fn start(&self, data: Listing<'_>) -> impl Future<Output = Result<Log>> + Send {
        ready(data).map(|input| {
            let fields = spend_data(&input)?;
            state(&self.state, &fields, input.started_at, self.mcp.id)
        })
    }
    fn success(&self, state: Log, counts: Counts<'_>) -> impl Future<Output = Result<()>> + Send {
        ready(state).map(move |mut active| {
            let outcome: Data = indexmap! {
                "allowed_server_count".to_owned() => log_value(&counts.allowed_server_count)?,
                "tool_count_total".to_owned() => log_value(&counts.tool_count_total)?,
                "per_server_tool_counts".to_owned() => log_value(&counts.per_server_tool_counts)?,
                "per_server_list_outcomes".to_owned() => log_value(&counts.per_server_list_outcomes)?,
            };
            let Some(Json::Object(metadata)) = active.litellm_params.get_mut("metadata") else {
                return Err(ExecuteError::Logging);
            };
            let Some(Json::Object(spend)) = metadata.get_mut("spend_logs_metadata") else {
                return Err(ExecuteError::Logging);
            };
            spend.extend(outcome);
            let params = active.litellm_params.clone();
            active.model_call_details.extend(params);
            let result = SuccessResult::Typed(convert(&counts.tools).map_err(rejected)?);
            let exit = SuccessExit::for_server(&self.state).map_err(logging_failed)?;
            let answered_at = counts.ended_at.fixed_offset();
            let log = Arc::new(Mutex::new(active));
            exit.log_full_reply(&log, FullReply { result, answered_at });
            Ok(())
        })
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
        let fields = spend_data(&data)?;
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
