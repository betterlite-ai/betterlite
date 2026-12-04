use std::collections::VecDeque;
use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::responses_handler::streams::AsyncResponsesEventStream;
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use betterlite_core::api::responses_mcp_results::McpToolResult;
use betterlite_core::api::responses_mcp_stream_loop::records::ToolExecutor;
use betterlite_core::api::responses_mcp_stream_round::error::StreamError;
use betterlite_core::api::responses_mcp_stream_round::log::{
    RoundDiagnostic, RoundLevel, RoundLog,
};
use betterlite_core::api::responses_mcp_stream_round::provider::{
    InitialAnswer, InitialProvider, ProviderStream,
};
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Clone, Deserialize)]
pub(crate) struct Input {
    pub params: ParameterMap,
    pub initial: ResponsesAPIStreamingResponse,
    pub followups: Vec<ResponsesAPIStreamingResponse>,
    pub results: Vec<McpToolResult>,
    #[serde(flatten)]
    pub failures: Failures,
    pub cancel: bool,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Failures {
    pub tool_failure: bool,
    pub followup_failure: bool,
}

pub(super) struct Script {
    pub spec: Input,
    pub requests: Mutex<Vec<ParameterMap>>,
    pub effects: Mutex<Vec<&'static str>>,
    pub logs: Mutex<Vec<Value>>,
    pub following: Mutex<VecDeque<ResponsesAPIStreamingResponse>>,
    pub active: AtomicUsize,
    pub started: Notify,
}

struct Active<'call>(&'call AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct Events(pub VecDeque<ResponsesAPIStreamingResponse>);
#[async_trait]
impl AsyncResponsesEventStream for Events {
    type Error = StreamError;
    async fn next_event(&mut self) -> Option<Result<ResponsesAPIStreamingResponse, StreamError>> {
        self.0.pop_front().map(Ok)
    }
}

#[async_trait]
impl ToolExecutor for Script {
    async fn execute_tools(
        &self,
        _input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("execute");
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(&self.active);
        self.started.notify_one();
        if self.spec.cancel {
            pending::<()>().await;
        }
        if self.spec.failures.tool_failure {
            return Err(ExecuteError::Logging);
        }
        Ok(self.spec.results.clone())
    }
}

#[async_trait]
impl InitialProvider for Script {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("followup");
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        if self.spec.failures.followup_failure {
            return Err(StreamError {
                status_code: Some(503),
                message: String::from("followup failure"),
            });
        }
        let next = self
            .following
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or_else(|| StreamError {
                status_code: None,
                message: String::from("missing scripted follow-up"),
            })?;
        Ok(InitialAnswer::Stream(ProviderStream {
            stream: Box::new(Events(VecDeque::from([next]))),
            model: None,
            litellm_metadata: None,
            custom_llm_provider: None,
            label: String::from("script"),
        }))
    }
}

impl RoundLog for Script {
    fn record(&self, diagnostic: RoundDiagnostic) {
        let level = match diagnostic.level {
            RoundLevel::Warning => "warning",
            RoundLevel::Error => "error",
            RoundLevel::Debug | RoundLevel::Traceback => return,
        };
        let message = diagnostic.message.split(':').next().unwrap_or_default();
        self.logs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(json!({"level": level, "message": message}));
    }
}
