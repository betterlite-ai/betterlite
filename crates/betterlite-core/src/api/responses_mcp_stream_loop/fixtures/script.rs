#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::future::pending;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_handler::streams::AsyncResponsesEventStream;
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_loop::ResponsesMcpStreamLoop;
use crate::api::responses_mcp_stream_loop::records::{ResponsesMcpStreamLoopInput, ToolExecutor};
use crate::api::responses_mcp_stream_round::error::StreamError;
use crate::api::responses_mcp_stream_round::input::{BaseIterator, RoundDeps, RoundInput};
use crate::api::responses_mcp_stream_round::log::{RoundDiagnostic, RoundLog};
use crate::api::responses_mcp_stream_round::provider::{
    InitialAnswer, InitialProvider, ProviderStream,
};
use crate::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use crate::api::responses_mcp_tool_selection::extract_tool_call_details;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_stream_hooks::events::nested_response;

#[derive(Default)]
pub(super) struct Script {
    pub(super) requests: Mutex<Vec<ParameterMap>>,
    pub(super) executed: Mutex<Vec<String>>,
    pub(super) results: Mutex<Option<Vec<McpToolResult>>>,
    pub(super) logs: Mutex<Vec<RoundDiagnostic>>,
    pub(super) remaining: AtomicUsize,
    pub(super) tool_failure: AtomicBool,
    pub(super) followup_failure: AtomicBool,
    pub(super) complete: AtomicBool,
    pub(super) block: AtomicBool,
    pub(super) active: AtomicUsize,
    pub(super) started: Notify,
}

struct Active<'call>(&'call AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ToolExecutor for Script {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(&self.active);
        self.started.notify_one();
        if self.block.load(Ordering::SeqCst) {
            pending::<()>().await;
        }
        if self.tool_failure.load(Ordering::SeqCst) {
            return Err(ExecuteError::Logging);
        }
        let scripted_results = self.results.lock().unwrap().clone();
        if let Some(scripted) = scripted_results {
            return Ok(scripted);
        }
        let mut results = Vec::new();
        for call in input.tool_calls {
            let details = extract_tool_call_details(call)?;
            self.executed
                .lock()
                .unwrap()
                .push(details.name.clone().unwrap());
            results.push(McpToolResult {
                tool_call_id: details.call_id,
                name: details.name,
                result: String::from("sunny"),
            });
        }
        Ok(results)
    }
}

impl RoundLog for Script {
    fn record(&self, diagnostic: RoundDiagnostic) {
        self.logs.lock().unwrap().push(diagnostic);
    }
}

pub(super) struct Events(pub(super) VecDeque<ResponsesAPIStreamingResponse>);
#[async_trait]
impl AsyncResponsesEventStream for Events {
    type Error = StreamError;
    async fn next_event(&mut self) -> Option<Result<ResponsesAPIStreamingResponse, StreamError>> {
        self.0.pop_front().map(Ok)
    }
}

#[async_trait]
impl InitialProvider for Script {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        self.requests.lock().unwrap().push(params.clone());
        if self.followup_failure.load(Ordering::SeqCst) {
            return Err(StreamError {
                status_code: Some(503),
                message: String::from("provider unavailable"),
            });
        }
        if self.complete.load(Ordering::SeqCst) {
            let response = nested_response(&completion(false)).unwrap().clone();
            return Ok(InitialAnswer::Complete(Box::new(response)));
        }
        let remaining = self.remaining.fetch_sub(1, Ordering::SeqCst);
        Ok(InitialAnswer::Stream(ProviderStream {
            stream: Box::new(Events(VecDeque::from([completion(remaining > 1)]))),
            model: None,
            litellm_metadata: None,
            custom_llm_provider: None,
            label: String::from("script"),
        }))
    }
}

pub(super) fn completion(tool: bool) -> ResponsesAPIStreamingResponse {
    let output = if tool {
        r#"[{"type":"reasoning","id":"reason","summary":[]},{"type":"function_call","id":"fc","call_id":"call","name":"weather","arguments":"{}","status":"completed"}]"#
    } else {
        "[]"
    };
    serde_json::from_str(&format!(r#"{{"type":"response.completed","sequence_number":1,"response":{{"id":"resp","created_at":1,"output":{output}}}}}"#)).unwrap()
}

pub(super) fn service(script: Arc<Script>, rounds: usize) -> ResponsesMcpStreamLoop<'static> {
    script.remaining.store(rounds, Ordering::SeqCst);
    let provider: Arc<dyn InitialProvider> = Arc::<Script>::clone(&script);
    let log: Arc<dyn RoundLog> = Arc::<Script>::clone(&script);
    let executor: Arc<dyn ToolExecutor> = script;
    let round = make_round(provider, log);
    ResponsesMcpStreamLoop::new(ResponsesMcpStreamLoopInput {
        round,
        executor,
        context: CallContext {
            auth: None,
            principal: PrincipalFacts::default(),
            call_id: Some(String::from("parent")),
            trace_id: None,
            tags: vec![String::from("tag")],
            guardrail_context: BTreeMap::new(),
            proxy_logging: false,
            key_header_name: None,
            upstream_header_names: Vec::new(),
        },
        limits: ApiLimits::default(),
        timeout: Duration::from_secs(30),
        cancellation: CancellationToken::new(),
    })
    .unwrap()
}

#[derive(Deserialize)]
struct WireEvent {
    #[serde(rename = "type")]
    kind: String,
    sequence_number: Option<i64>,
    response: Option<Output>,
}
#[derive(Deserialize)]
struct Output {
    output: Vec<Item>,
}
#[derive(Deserialize)]
struct Item {
    r#type: String,
}

pub(super) struct View {
    pub(super) kind: String,
    pub(super) sequence: Option<i64>,
    pub(super) output_types: Vec<String>,
}

pub(super) async fn collect(service: &mut ResponsesMcpStreamLoop<'_>, limit: usize) -> Vec<View> {
    let mut events = Vec::new();
    while events.len() < limit {
        let Some(result) = service.next().await.unwrap() else {
            break;
        };
        let wire: WireEvent =
            serde_json::from_str(&serde_json::to_string(&result.event).unwrap()).unwrap();
        events.push(View {
            kind: wire.kind,
            sequence: wire.sequence_number,
            output_types: wire.response.map_or_else(Vec::new, |response| {
                response
                    .output
                    .into_iter()
                    .map(|item| item.r#type)
                    .collect()
            }),
        });
    }
    events
}

fn make_round(
    provider: Arc<dyn InitialProvider>,
    log: Arc<dyn RoundLog>,
) -> ResponsesMcpStreamRound {
    ResponsesMcpStreamRound::new(
        RoundInput {
            base_iterator: Some(BaseIterator::Stream(Box::new(Events(VecDeque::from([
                completion(true),
            ]))))),
            mcp_events: Vec::new(),
            tool_server_map: BTreeMap::from([(String::from("weather"), String::from("server"))]),
            mcp_tools_with_litellm_proxy: serde_json::from_str(r#"[{"require_approval":"never"}]"#)
                .unwrap(),
            user_api_key_auth: None,
            original_request_params: serde_json::from_str(
                r#"{"model":"test","input":"hi","tools":[],"tool_choice":"required","store":false}"#,
            )
            .unwrap(),
            client_side_auth_header_name: String::from("x-mcp-auth"),
        },
        RoundDeps {
            provider,
            log,
            ids: Arc::new(|| String::from("1234567890")),
        },
    )
    .unwrap()
}
