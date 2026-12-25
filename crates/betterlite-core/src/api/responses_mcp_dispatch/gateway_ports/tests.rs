#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::{HiddenParams, Json};
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde_json::value::RawValue;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_destination::RequestData;
use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_create::bridge::{Created, StampedResponse};
use crate::api::responses_create::execute::mock_responses_api_response;
use crate::api::responses_create_http::service::{CreateLive, StreamSetup};
use crate::api::responses_file_search_loop::ports::{FollowUpRequest, ResponsesFollowUp as _};
use crate::api::responses_mcp_dispatch::GatewayCreate;
use crate::api::responses_mcp_dispatch::records::DispatchCall;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_execute::logging::{ExecutionLog, LogRequest, ToolLog};
use crate::api::responses_mcp_execute::records::{CallContext, ToolRequest};
use crate::api::responses_mcp_execute::{McpToolExecution, ResponsesMcpExecuteInput};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_loop::records::ToolExecutor as _;
use crate::api::responses_mcp_stream_round::provider::{InitialAnswer, InitialProvider as _};
use crate::api::responses_mcp_tool_selection::McpToolCall;
use crate::api::responses_parameters::mcp_headers::McpHeaders;
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_stream_driver::source::PrefetchedSource;
use crate::api::responses_tool_namespaces::values::Fields;

use super::{GatewayFollowUp, GatewayInitialProvider, GatewayPortError, OwnedMcpExecute};

const EVENT: &str = r#"{"type":"response.completed","sequence_number":1,"response":{"id":"resp_1","created_at":1,"output":[]}}"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the scripted create ran out of answers")]
struct ScriptedFailure;

struct FakeCreate {
    answers: Mutex<VecDeque<Created<()>>>,
    calls: Mutex<Vec<DispatchCall>>,
}

impl FakeCreate {
    fn answering(answers: Vec<Created<()>>) -> Self {
        Self {
            answers: Mutex::new(VecDeque::from(answers)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<DispatchCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl GatewayCreate for FakeCreate {
    type Error = ScriptedFailure;

    async fn create(&self, call: &DispatchCall) -> Result<Created<()>, ScriptedFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.clone());
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or(ScriptedFailure)
    }
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn response(id: &str) -> Created<()> {
    let mut answer = mock_responses_api_response(Some(id)).unwrap();
    answer.id = id.to_owned();
    Created::Responses(Box::new(StampedResponse {
        response: answer,
        hidden: HiddenParams::new(),
    }))
}

fn follow_up_request<'call>(
    input: &'call Json,
    tools: &'call [Json],
    kwargs: &'call Fields,
) -> FollowUpRequest<'call> {
    FollowUpRequest {
        input,
        model: "gpt-5",
        tools: Some(tools),
        kwargs,
        internal: false,
    }
}

#[tokio::test]
async fn follow_up_converts_request() {
    let fake = FakeCreate::answering(vec![response("resp_follow_up")]);
    let port = GatewayFollowUp { create: &fake };
    let input = Json::Text(String::from("what is the weather"));
    let tools = vec![json(r#"{"type":"function","name":"lookup"}"#)];
    let kwargs: Fields = IndexMap::from([(String::from("temperature"), json("0.5"))]);
    let answer = port
        .call(follow_up_request(&input, &tools, &kwargs))
        .await
        .unwrap();
    assert_eq!(answer.id, "resp_follow_up");
    let calls = fake.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, "gpt-5");
    assert_eq!(calls[0].previous_response_id, None);
    assert_eq!(calls[0].params.get("temperature"), Some(&value("0.5")));
    let recorded = serde_json::to_string(&calls[0].tools).unwrap();
    assert!(recorded.contains(r#""name":"lookup""#));
    let sent_input = serde_json::to_string(&calls[0].input).unwrap();
    assert_eq!(sent_input, r#""what is the weather""#);
}

#[tokio::test]
async fn follow_up_rejects_other_answers() {
    let raw = RawValue::from_string(String::from(r#"{"id":"resp_raw"}"#)).unwrap();
    let fake = FakeCreate::answering(vec![Created::Raw(raw)]);
    let port = GatewayFollowUp { create: &fake };
    let input = Json::Text(String::from("hi"));
    let kwargs: Fields = IndexMap::new();
    let failure = port
        .call(follow_up_request(&input, &[], &kwargs))
        .await
        .unwrap_err();
    assert!(matches!(failure, GatewayPortError::UnexpectedAnswer));
}

fn live() -> Created<()> {
    let source = PrefetchedSource::new(vec![Ok(EVENT.as_bytes().to_vec())]);
    Created::Live(Box::new(CreateLive {
        setup: StreamSetup {
            model: String::from("gpt-5"),
            custom_llm_provider: String::from("openai"),
            litellm_metadata: None,
            request_data: None,
            call_type: Some(String::from("responses")),
        },
        source: Box::new(source),
    }))
}

fn provider_params() -> ParameterMap {
    [
        (
            String::from("input"),
            JsonValue::Text(String::from("what is the weather")),
        ),
        (
            String::from("model"),
            JsonValue::Text(String::from("gpt-5")),
        ),
        (
            String::from("previous_response_id"),
            JsonValue::Text(String::from("resp_first")),
        ),
        (
            String::from("tools"),
            value(r#"[{"type":"function","name":"lookup"}]"#),
        ),
        (String::from("temperature"), value("0.5")),
    ]
    .into_iter()
    .collect()
}

#[tokio::test]
async fn initial_provider_answers() {
    let fake = FakeCreate::answering(vec![live(), response("resp_complete")]);
    let port = GatewayInitialProvider { create: &fake };
    let params = provider_params();
    let InitialAnswer::Stream(mut stream) = port.create_initial(&params).await.unwrap() else {
        panic!("a live create answer becomes the round's stream");
    };
    let event = stream.stream.next_event().await.unwrap().unwrap();
    let text = serde_json::to_string(&event).unwrap();
    assert!(text.contains("response.completed"));
    assert!(stream.stream.next_event().await.is_none());
    let calls = fake.calls();
    assert_eq!(calls[0].params.get("stream"), Some(&JsonValue::Bool(true)));
    assert_eq!(calls[0].model, "gpt-5");
    assert_eq!(
        calls[0].previous_response_id,
        Some(String::from("resp_first"))
    );
    assert_eq!(calls[0].params.get("temperature"), Some(&value("0.5")));
    assert_eq!(calls[0].params.get("model"), None);
    assert_eq!(calls[0].params.get("input"), None);
    let answer = port.create_initial(&params).await.unwrap();
    let InitialAnswer::Complete(complete) = answer else {
        panic!("a Responses answer becomes an initial response");
    };
    assert_eq!(complete.id, "resp_complete");
}

struct FakePort {
    result: CallToolResult,
    calls: Mutex<usize>,
}

#[async_trait]
impl McpToolExecution for FakePort {
    async fn get_mcp_server_by_name(&self, _name: &str) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(None)
    }

    async fn get_server_from_tool_name(
        &self,
        _name: &str,
    ) -> Result<Option<MCPServer>, ExecuteError> {
        Ok(None)
    }

    async fn resolve_display_name(
        &self,
        name: &str,
        _server: &MCPServer,
    ) -> Result<String, ExecuteError> {
        Ok(name.to_owned())
    }

    async fn call_tool(&self, _call: &ToolRequest<'_>) -> Result<CallToolResult, ExecuteError> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        drop(calls);
        Ok(self.result.clone())
    }

    async fn post_mcp_call_hook(
        &self,
        _data: &RequestData,
        _context: &CallContext,
        response: CallToolResult,
    ) -> Result<CallToolResult, ExecuteError> {
        Ok(response)
    }

    async fn post_call_failure_hook(
        &self,
        _call: &LogRequest,
        _context: &CallContext,
        _failure: &ExecuteError,
        _traceback_limit: i64,
    ) -> Result<(), ExecuteError> {
        Ok(())
    }
}

struct FakeLog(Mutex<usize>);

#[async_trait]
impl ExecutionLog for FakeLog {
    fn now(&self) -> DateTime<Utc> {
        "2026-01-01T00:00:00Z".parse().unwrap()
    }

    fn new_call_id(&self) -> String {
        String::from("call-1")
    }

    async fn initialize(
        &self,
        _request: &LogRequest,
    ) -> Result<Option<Box<dyn ToolLog>>, ExecuteError> {
        let mut calls = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        drop(calls);
        Ok(None)
    }
}

fn weather_executor(port: &Arc<FakePort>, log: &Arc<FakeLog>) -> OwnedMcpExecute {
    OwnedMcpExecute {
        port: Arc::<FakePort>::clone(port),
        logging: Arc::<FakeLog>::clone(log),
        settings: Settings {
            traceback_lines: 100,
        },
        limits: ApiLimits::default(),
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(5),
    }
}

async fn run_weather(execute: &OwnedMcpExecute) -> Vec<McpToolResult> {
    let tool_server_map = BTreeMap::from([(String::from("get_weather"), String::from("weather"))]);
    let calls = vec![McpToolCall::Fields(BTreeMap::from([
        (
            String::from("name"),
            Json::Text(String::from("get_weather")),
        ),
        (String::from("arguments"), Json::Text(String::from("{}"))),
        (String::from("call_id"), Json::Text(String::from("call_1"))),
    ]))];
    let headers = McpHeaders {
        auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: None,
    };
    let context = CallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: Some(String::from("call-1")),
        trace_id: None,
        tags: Vec::new(),
        guardrail_context: BTreeMap::new(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    };
    execute
        .execute_tools(&ResponsesMcpExecuteInput {
            tool_server_map: &tool_server_map,
            tool_calls: &calls,
            headers: &headers,
            context: &context,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn owned_executor_runs_tools() {
    let port = Arc::new(FakePort {
        result: serde_json::from_str(r#"{"content":[{"type":"text","text":"sunny"}]}"#).unwrap(),
        calls: Mutex::new(0),
    });
    let log = Arc::new(FakeLog(Mutex::new(0)));
    let execute = weather_executor(&port, &log);
    let results = run_weather(&execute).await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].result, "sunny");
    assert_eq!(results[0].tool_call_id, Some(String::from("call_1")));
    assert_eq!(*port.calls.lock().unwrap(), 1);
    assert_eq!(*log.0.lock().unwrap(), 1);
}
