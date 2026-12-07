#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::vector_store_records::records::vector::{
    VectorStoreSearchResponse, VectorStoreSearchResult,
};
use betterlite_openai::response_input::{ResponsesInput, ResponsesTool};
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use super::records::{
    CallFlag, DispatchCall, DispatchCallParams, DispatchDiagnostic, DispatchDiscovery,
    DispatchExecution, DispatchRequest, DispatchSettings, FileSearchCallParams, FileSearchDispatch,
    FileSearchProvider, ResponsesMcpAnswer, ResponsesMcpDispatchInput, ResponsesMcpDispatchResult,
    ResponsesMcpHandled, ResponsesMcpStreaming,
};
use super::{GatewayCreate, RefetchTools, ResponsesMcpDispatch};
use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_create::bridge::{Created, StampedResponse};
use crate::api::responses_create::execute::mock_responses_api_response;
use crate::api::responses_file_search_loop::ResponsesFileSearchLoopResult;
use crate::api::responses_file_search_loop::ports::{
    FollowUpRequest, ResponsesFollowUp, SearchRequest, VectorStoreSearches,
};
use crate::api::responses_file_search_loop::records::{ClockSource, IdSource};
use crate::api::responses_json::json_value;
use crate::api::responses_mcp_discovery::records::{GuardrailContext, McpRequestContext};
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_followup::records::{MetadataAuth, StreamingAuth};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_loop::records::ToolExecutor;
use crate::api::responses_mcp_stream_round::error::StreamError;
use crate::api::responses_mcp_stream_round::log::{RoundDiagnostic, RoundLevel, RoundLog};
use crate::api::responses_mcp_stream_round::provider::{InitialAnswer, InitialProvider};
use crate::api::responses_mcp_tool_selection::McpToolCall;
use crate::api::responses_parameters::mcp_headers::McpHeaders;
use crate::api::responses_provider_selection::ParameterMap;

const MODEL: &str = "gpt-5";
const GATEWAY_TOOL: &str = r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather","server_label":"weather","require_approval":"always"}"#;
const AUTO_GATEWAY_TOOL: &str = r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather","server_label":"weather","require_approval":"never"}"#;
const NATIVE_TOOL: &str =
    r#"{"type":"mcp","server_url":"https://native.example.com/mcp","server_label":"native"}"#;
const FUNCTION_TOOL: &str = r#"{"type":"function","name":"lookup","parameters":{"type":"object"}}"#;
const TRANSFORMED_TOOL: &str = r#"{"type":"function","name":"get_weather","description":"a lookup","parameters":{"type":"object","properties":{},"additionalProperties":false},"strict":false}"#;
const EXPECTED_FOLLOW_UP_INPUT: &str = r#"[{"type":"message","role":"user","content":"what is the weather"},{"type":"function_call","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"Paris\"}"},{"type":"function_call_output","call_id":"call_1","output":"sunny"}]"#;
const SHORT_ID: &str = "0123456789abcdef0123456789abcdef";
const OTHER_ID: &str = "fedcba9876543210fedcba9876543210";

fn parse<T>(text: &str) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_str(text).unwrap()
}

fn params(entries: &[(&str, &str)]) -> ParameterMap {
    entries
        .iter()
        .map(|(name, value)| (String::from(*name), parse::<JsonValue>(value)))
        .collect()
}

fn ids(values: &[&str]) -> IdSource {
    let remaining = Arc::new(Mutex::new(
        values
            .iter()
            .map(|value| String::from(*value))
            .collect::<VecDeque<String>>(),
    ));
    Arc::new(move || {
        remaining
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| String::from(SHORT_ID))
    })
}

fn clock() -> ClockSource {
    Arc::new(|| Decimal::from(1_700_000_000_i64))
}

fn response(id: &str, output: &str) -> ResponsesApiResponse {
    parse(&format!(
        r#"{{"id":"{id}","created_at":1700000000,"model":"{MODEL}","status":"completed","output":[{output}]}}"#
    ))
}

fn message_output(text: &str) -> String {
    format!(
        r#"{{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{{"type":"output_text","text":"{text}","annotations":[]}}]}}"#
    )
}

fn stamped(response: ResponsesApiResponse) -> Created<()> {
    Created::Responses(Box::new(StampedResponse {
        response,
        hidden: HiddenParams::new(),
    }))
}

fn tool(name: &str) -> McpTool {
    McpTool {
        name: String::from(name),
        description: Some(String::from("a lookup")),
        input_schema: Some(parse(r#"{"type":"object"}"#)),
        extra: Object::new(),
    }
}

fn discovery(tools: Vec<McpTool>, servers: &[(&str, &str)]) -> DispatchDiscovery {
    let mut tool_server_map = BTreeMap::new();
    for (name, url) in servers {
        tool_server_map.insert(String::from(*name), String::from(*url));
    }
    DispatchDiscovery {
        context: McpRequestContext {
            user_api_key_auth: None,
            headers: McpHeaders {
                auth_header: None,
                server_auth_headers: None,
                oauth2_headers: None,
                raw_headers: None,
            },
            request_tags: Vec::new(),
            litellm_trace_id: Some(String::from("trace-1")),
            litellm_call_id: Some(String::from("call-1")),
            guardrail_context: GuardrailContext {
                model: None,
                metadata: IndexMap::new(),
            },
        },
        tools,
        tool_server_map,
    }
}

fn input(
    tools: Option<&str>,
    discovered: Vec<McpTool>,
    servers: &[(&str, &str)],
) -> ResponsesMcpDispatchInput {
    let request = DispatchRequest {
        input: ResponsesInput::Text(String::from("what is the weather")),
        model: String::from(MODEL),
        previous_response_id: Some(String::from("resp_previous")),
    };
    let call = DispatchCallParams::default();
    let kwargs = params(&[("litellm_trace_id", "\"trace-1\"")]);
    let parsed = tools.map(parse);
    let discovery_input = discovery(discovered, servers);
    ResponsesMcpDispatchInput {
        request,
        call,
        kwargs,
        tools: parsed,
        served_names: Vec::new(),
        discovery: discovery_input,
        auth: StreamingAuth {
            direct: None,
            metadata: MetadataAuth::Absent,
        },
        execution: DispatchExecution::default(),
        file_search: FileSearchDispatch::default(),
        skip_mcp_handler: false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the scripted answer ran out")]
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
        take(&mut *self.calls.lock().unwrap())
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

struct Executed {
    calls: Vec<McpToolCall>,
    tool_server_map: BTreeMap<String, String>,
    auth: bool,
    trace_id: Option<String>,
}

struct FakeExecutor {
    results: Vec<McpToolResult>,
    seen: Mutex<Vec<Executed>>,
}

impl FakeExecutor {
    fn returning(results: Vec<McpToolResult>) -> Self {
        Self {
            results,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<Executed> {
        take(&mut *self.seen.lock().unwrap())
    }
}

#[async_trait]
impl ToolExecutor for FakeExecutor {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Executed {
                calls: input.tool_calls.to_vec(),
                tool_server_map: input.tool_server_map.clone(),
                auth: input.context.auth.is_some(),
                trace_id: input.context.trace_id.clone(),
            });
        Ok(self.results.clone())
    }
}

struct RecordedFollowUp {
    input: Json,
    model: String,
    tools: Option<Vec<Json>>,
    kwargs: ParameterMap,
}

struct FakeFollowUp {
    answers: Mutex<VecDeque<ResponsesApiResponse>>,
    calls: Mutex<Vec<RecordedFollowUp>>,
}

impl FakeFollowUp {
    fn answering(answers: Vec<ResponsesApiResponse>) -> Self {
        Self {
            answers: Mutex::new(VecDeque::from(answers)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, request: &FollowUpRequest<'_>) {
        self.calls.lock().unwrap().push(RecordedFollowUp {
            input: request.input.clone(),
            model: request.model.to_owned(),
            tools: request.tools.map(<[Json]>::to_vec),
            kwargs: request
                .kwargs
                .iter()
                .map(|(name, value)| (name.clone(), json_value(value)))
                .collect(),
        });
    }

    fn calls(&self) -> Vec<RecordedFollowUp> {
        take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl ResponsesFollowUp for FakeFollowUp {
    type Error = ScriptedFailure;

    async fn call(
        &self,
        request: FollowUpRequest<'_>,
    ) -> Result<ResponsesApiResponse, ScriptedFailure> {
        self.record(&request);
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or(ScriptedFailure)
    }
}

struct RecordedSearch {
    vector_store_id: String,
    query: String,
}

struct FakeSearches {
    results: Vec<VectorStoreSearchResult>,
    seen: Mutex<Vec<RecordedSearch>>,
}

impl FakeSearches {
    fn returning(results: Vec<VectorStoreSearchResult>) -> Self {
        Self {
            results,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<RecordedSearch> {
        take(&mut *self.seen.lock().unwrap())
    }
}

#[async_trait]
impl VectorStoreSearches for FakeSearches {
    type Error = ScriptedFailure;

    async fn asearch(
        &self,
        request: SearchRequest<'_>,
    ) -> Result<VectorStoreSearchResponse, ScriptedFailure> {
        let vector_store_id = String::from(request.vector_store_id);
        let query = String::from(request.query);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedSearch {
                vector_store_id,
                query,
            });
        let data = Some(self.results.clone());
        Ok(VectorStoreSearchResponse {
            data,
            object: None,
            search_query: None,
            extra: BTreeMap::new(),
        })
    }
}

struct FakeRefetch {
    tools: Vec<McpTool>,
    calls: Mutex<usize>,
}

impl FakeRefetch {
    fn returning(tools: Vec<McpTool>) -> Self {
        Self {
            tools,
            calls: Mutex::new(0),
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl RefetchTools for FakeRefetch {
    type Error = ScriptedFailure;

    async fn refetch(
        &self,
        _input: &ResponsesMcpDispatchInput,
    ) -> Result<Vec<McpTool>, ScriptedFailure> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
        drop(calls);
        Ok(self.tools.clone())
    }
}

struct FakeProvider {
    answer: Mutex<Option<InitialAnswer>>,
    params: Mutex<Vec<ParameterMap>>,
}

impl FakeProvider {
    fn complete(response: ResponsesApiResponse) -> Self {
        Self {
            answer: Mutex::new(Some(InitialAnswer::Complete(Box::new(response)))),
            params: Mutex::new(Vec::new()),
        }
    }

    fn params(&self) -> Vec<ParameterMap> {
        self.params.lock().unwrap().clone()
    }
}

#[async_trait]
impl InitialProvider for FakeProvider {
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        self.params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| StreamError {
                status_code: None,
                message: String::from("the scripted provider ran out of answers"),
            })
    }
}

struct FakeLog(Mutex<Vec<RoundDiagnostic>>);

impl FakeLog {
    fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn messages(&self) -> Vec<(RoundLevel, String)> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|entry| (entry.level, entry.message.clone()))
            .collect()
    }
}

impl RoundLog for FakeLog {
    fn record(&self, diagnostic: RoundDiagnostic) {
        self.0.lock().unwrap().push(diagnostic);
    }
}

struct Fakes {
    create: FakeCreate,
    executor: FakeExecutor,
    follow_up: FakeFollowUp,
    searches: FakeSearches,
    refetch: FakeRefetch,
    provider: Arc<FakeProvider>,
    log: Arc<FakeLog>,
    ids: IdSource,
}

fn dispatch(
    ports: &Fakes,
) -> ResponsesMcpDispatch<'_, FakeCreate, FakeFollowUp, FakeSearches, FakeRefetch> {
    let provider = Arc::clone(&ports.provider);
    let round_log = Arc::clone(&ports.log);
    ResponsesMcpDispatch {
        create: &ports.create,
        executor: &ports.executor,
        follow_up: &ports.follow_up,
        searches: &ports.searches,
        refetch: &ports.refetch,
        provider,
        round_log,
        ids: Arc::clone(&ports.ids),
        clock: clock(),
        limits: ApiLimits::default(),
        settings: DispatchSettings {
            client_side_auth_header_name: String::from("x-mcp-auth"),
        },
    }
}

fn handled(result: ResponsesMcpDispatchResult) -> ResponsesMcpHandled {
    match result {
        ResponsesMcpDispatchResult::Handled(handled) => *handled,
        ResponsesMcpDispatchResult::Direct | ResponsesMcpDispatchResult::FileSearch(_) => {
            panic!("the dispatch had to handle the call")
        }
    }
}

fn debug(message: String) -> DispatchDiagnostic {
    DispatchDiagnostic {
        level: String::from("debug"),
        message,
    }
}

fn tools_value(tools: Option<&[ResponsesTool]>) -> Json {
    parse(&serde_json::to_string(&tools).unwrap())
}

fn ports(
    create: FakeCreate,
    executor: FakeExecutor,
    follow_up: FakeFollowUp,
    searches: FakeSearches,
    ids: IdSource,
) -> Fakes {
    Fakes {
        create,
        executor,
        follow_up,
        searches,
        refetch: FakeRefetch::returning(Vec::new()),
        provider: Arc::new(FakeProvider::complete(
            mock_responses_api_response(Some("hi")).unwrap(),
        )),
        log: Arc::new(FakeLog::new()),
        ids,
    }
}

#[tokio::test]
async fn native_mcp_forward() {
    let tools = format!("[{GATEWAY_TOOL},{NATIVE_TOOL},{FUNCTION_TOOL}]");
    let call = input(
        Some(&tools),
        vec![tool("get_weather")],
        &[("weather", "litellm_proxy/mcp/weather")],
    );
    let answer = mock_responses_api_response(Some("hi")).unwrap();
    let expected_id = answer.id.clone();
    let ports = ports(
        FakeCreate::answering(vec![stamped(answer)]),
        FakeExecutor::returning(Vec::new()),
        FakeFollowUp::answering(Vec::new()),
        FakeSearches::returning(Vec::new()),
        ids(&[]),
    );
    let result = dispatch(&ports).run(&call).await.unwrap();
    let handled = handled(result);
    let ResponsesMcpAnswer::Created(Created::Responses(created)) = handled.answer else {
        panic!("a non-streaming gateway call answers with a response");
    };
    assert_eq!(created.response.id, expected_id);
    check_native_forward(&ports);
    assert_eq!(
        handled.diagnostics,
        vec![debug(format!("Initial response {expected_id}"))]
    );
}

// the one base call carries the transformed tools and the gateway flags, and no port ran
fn check_native_forward(ports: &Fakes) {
    let mut calls = ports.create.calls();
    assert_eq!(calls.len(), 1);
    assert!(ports.executor.seen().is_empty());
    assert!(ports.follow_up.calls().is_empty());
    let only = calls.remove(0);
    assert_eq!(ports.refetch.calls(), 0);
    assert_eq!(only.model, MODEL);
    assert_eq!(
        only.previous_response_id,
        Some(String::from("resp_previous"))
    );
    assert_eq!(
        only.params.get("_skip_mcp_handler"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(only.params.get("stream"), Some(&JsonValue::Null));
    let expected_tools: Json = parse(&format!(
        "[{TRANSFORMED_TOOL},{NATIVE_TOOL},{FUNCTION_TOOL}]"
    ));
    assert_eq!(tools_value(only.tools.as_deref()), expected_tools);
}

#[rstest]
#[case::store_disabled(Some(false))]
#[case::store_enabled(None)]
#[tokio::test]
async fn gateway_mcp_round(#[case] store: Option<bool>) {
    let call = auto_round_input(store);
    let ports = auto_round_ports();
    let result = dispatch(&ports).run(&call).await.unwrap();
    let handled = handled(result);
    let ResponsesMcpAnswer::Created(Created::Responses(answer)) = handled.answer else {
        panic!("an auto-executed gateway call answers with a response");
    };
    assert_eq!(answer.response.id, "resp_final");
    assert_eq!(answer.response.output.len(), 3);
    let fetched = serde_json::to_string(&answer.response.output[1]).unwrap();
    assert!(fetched.contains("get_weather"));
    check_gateway_round(store, &ports, &handled.diagnostics);
}

fn auto_round_input(store: Option<bool>) -> ResponsesMcpDispatchInput {
    let tools = format!("[{AUTO_GATEWAY_TOOL},{FUNCTION_TOOL}]");
    let mut call = input(
        Some(&tools),
        vec![tool("get_weather")],
        &[("weather", "litellm_proxy/mcp/weather")],
    );
    call.call.store = store.map(CallFlag);
    call.call.tool_choice = Some(Json::Text(String::from("auto")));
    call
}

// the gateway answers with the tool call, executes it, and asks a follow-up without tool_choice
fn auto_round_ports() -> Fakes {
    let initial = response(
        "resp_initial",
        r#"{"type":"function_call","id":"fc_1","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"Paris\"}","status":"completed"}"#,
    );
    let final_answer = response("resp_final", &message_output("sunny"));
    let mut fakes = ports(
        FakeCreate::answering(vec![stamped(initial), stamped(final_answer)]),
        FakeExecutor::returning(vec![McpToolResult {
            tool_call_id: Some(String::from("call_1")),
            result: String::from("sunny"),
            name: Some(String::from("get_weather")),
        }]),
        FakeFollowUp::answering(Vec::new()),
        FakeSearches::returning(Vec::new()),
        ids(&[SHORT_ID, OTHER_ID]),
    );
    fakes.refetch = FakeRefetch::returning(vec![tool("get_weather")]);
    fakes
}

fn check_gateway_round(store: Option<bool>, ports: &Fakes, diagnostics: &[DispatchDiagnostic]) {
    let calls = ports.create.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(ports.refetch.calls(), 1);
    check_initial_call(&calls[0]);
    let executed = ports.executor.seen().remove(0);
    check_executed_call(&executed);
    check_follow_up_call(store, &calls);
    assert_eq!(
        diagnostics,
        &[debug(String::from("Initial response resp_initial"))]
    );
}

fn check_initial_call(call: &DispatchCall) {
    assert_eq!(call.params.get("stream"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        call.params.get("_skip_mcp_handler"),
        Some(&JsonValue::Bool(true))
    );
}

fn check_executed_call(executed: &Executed) {
    assert_eq!(executed.calls.len(), 1);
    assert_eq!(
        executed.tool_server_map["weather"],
        "litellm_proxy/mcp/weather"
    );
    assert!(!executed.auth);
    assert_eq!(executed.trace_id, Some(String::from("trace-1")));
}

fn check_follow_up_call(store: Option<bool>, calls: &[DispatchCall]) {
    let expected_previous = match store {
        Some(false) => Some(String::from("resp_previous")),
        Some(true) | None => Some(String::from("resp_initial")),
    };
    assert_eq!(calls[1].previous_response_id, expected_previous);
    assert_eq!(calls[1].params.get("stream"), Some(&JsonValue::Bool(false)));
    assert_eq!(calls[1].params.get("tool_choice"), None);
    assert_eq!(calls[1].tools, calls[0].tools);
    let follow_up_input: Json = parse(&serde_json::to_string(&calls[1].input).unwrap());
    let expected_input: Json = parse(EXPECTED_FOLLOW_UP_INPUT);
    assert_eq!(follow_up_input, expected_input);
}

#[rstest]
#[case::unknown_provider(None, true)]
#[case::provider_without_native_search(Some(false), true)]
#[case::provider_with_native_search(Some(true), false)]
#[tokio::test]
async fn file_search_dispatch(#[case] supports_native: Option<bool>, #[case] emulated: bool) {
    let first = response(
        "resp_first",
        r#"{"type":"function_call","id":"fc_fs","call_id":"call_fs","name":"litellm_file_search","arguments":"{\"queries\":[\"pricing\"]}","status":"completed"}"#,
    );
    let final_answer = response("resp_final", &message_output("around $20"));
    let ports = ports(
        FakeCreate::answering(Vec::new()),
        FakeExecutor::returning(Vec::new()),
        FakeFollowUp::answering(vec![first, final_answer]),
        FakeSearches::returning(vec![parse(
            r#"{"file_id":"file_1","filename":"pricing.md","content":[{"type":"text","text":"$20 per seat"}]}"#,
        )]),
        ids(&[SHORT_ID, OTHER_ID, SHORT_ID, OTHER_ID]),
    );
    let call = file_search_input(supports_native);
    let result = dispatch(&ports).run(&call).await.unwrap();
    if emulated {
        let ResponsesMcpDispatchResult::FileSearch(found) = result else {
            panic!("a file_search tool the provider cannot run natively uses the emulated loop");
        };
        check_file_search(&ports, &found);
    } else {
        assert!(matches!(result, ResponsesMcpDispatchResult::Direct));
        assert!(ports.follow_up.calls().is_empty());
        assert!(ports.searches.seen().is_empty());
    }
    assert!(ports.create.calls().is_empty());
}

fn file_search_input(supports_native: Option<bool>) -> ResponsesMcpDispatchInput {
    let tools = r#"[{"type":"file_search","vector_store_ids":["vs_1"]}]"#;
    let mut call = input(Some(tools), Vec::new(), &[]);
    call.call.stream = Some(CallFlag(true));
    call.kwargs.insert(
        String::from("litellm_call_id"),
        JsonValue::Text(String::from("call-1")),
    );
    call.kwargs
        .insert(String::from("aresponses"), JsonValue::Bool(true));
    call.file_search = FileSearchDispatch {
        has_file_search_tool: true,
        provider: supports_native.map(|native| FileSearchProvider {
            supports_native_file_search: native,
        }),
        use_chat_completions_api: false,
        call: FileSearchCallParams::default(),
    };
    call
}

fn check_file_search(ports: &Fakes, found: &ResponsesFileSearchLoopResult) {
    let calls = ports.follow_up.calls();
    assert_eq!(calls.len(), 2);
    check_file_search_call(&calls[0]);
    assert_eq!(calls[1].tools, None);
    check_file_search_searches(ports, found);
}

fn check_file_search_call(call: &RecordedFollowUp) {
    assert_eq!(call.model, MODEL);
    assert_eq!(call.input, Json::Text(String::from("what is the weather")));
    let text = serde_json::to_string(&call.tools).unwrap();
    assert!(text.contains(r#""name":"litellm_file_search""#));
    assert!(!text.contains("vector_store_ids"));
    assert_eq!(call.kwargs.get("stream"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        call.kwargs.get("litellm_trace_id"),
        Some(&JsonValue::Text(String::from("trace-1")))
    );
    assert_eq!(call.kwargs.get("litellm_call_id"), None);
    assert_eq!(call.kwargs.get("aresponses"), None);
    assert_eq!(
        call.kwargs.get("previous_response_id"),
        Some(&JsonValue::Text(String::from("resp_previous")))
    );
    assert_eq!(call.kwargs.get("service_tier"), Some(&JsonValue::Null));
    assert_eq!(call.kwargs.get("safety_identifier"), Some(&JsonValue::Null));
}

fn check_file_search_searches(ports: &Fakes, found: &ResponsesFileSearchLoopResult) {
    let searches = ports.searches.seen();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0].vector_store_id, "vs_1");
    assert_eq!(searches[0].query, "pricing");
    assert_eq!(found.response.id, "resp_final");
    assert_eq!(found.searches.len(), 1);
    assert_eq!(found.searches[0].result_count, 1);
    assert!(!found.searches[0].failed);
}

#[rstest]
#[case::without_tools(false)]
#[case::skip_mcp_handler(true)]
#[tokio::test]
async fn no_tools_direct_call(#[case] gateway: bool) {
    let mut call = input(None, Vec::new(), &[]);
    if gateway {
        call.tools = Some(parse(&format!("[{GATEWAY_TOOL}]")));
        call.skip_mcp_handler = true;
    }
    let ports = ports(
        FakeCreate::answering(Vec::new()),
        FakeExecutor::returning(Vec::new()),
        FakeFollowUp::answering(Vec::new()),
        FakeSearches::returning(Vec::new()),
        ids(&[]),
    );
    let result = dispatch(&ports).run(&call).await.unwrap();
    assert!(matches!(result, ResponsesMcpDispatchResult::Direct));
    assert!(ports.create.calls().is_empty());
    assert!(ports.executor.seen().is_empty());
    assert!(ports.follow_up.calls().is_empty());
    assert!(ports.provider.params().is_empty());
    assert_eq!(ports.refetch.calls(), 0);
}

// a request with no tools at all keeps the create call's tools absent instead of sending an empty array
#[test]
fn prepare_tools_without_tools_keeps_all_absent() {
    let call = input(None, Vec::new(), &[]);
    let prepared = super::prepare::prepare_tools(&call).unwrap();
    assert!(prepared.all.is_none());
    assert!(prepared.gateway_fields.is_empty());
    assert!(!prepared.uses_gateway);
}

// the follow-up port hands the file search loop's JSON tools back to the typed create call (main.py:378-L385)
#[test]
fn follow_up_tools_stay_typed() {
    let found: Vec<Json> = vec![parse(r#"{"type":"function","name":"lookup"}"#)];
    let converted = super::adapter::converted_tools(&found).unwrap();
    let expected: Json = parse(r#"[{"type":"function","name":"lookup"}]"#);
    assert_eq!(tools_value(Some(converted.as_slice())), expected);
}

// a create answer that is not a Responses response goes back unchanged without tool execution (main.py:327)
#[tokio::test]
async fn gateway_mcp_round_keeps_a_non_response_answer() {
    let call = auto_round_input(None);
    let raw = RawValue::from_string(String::from("{\"id\":\"resp_raw\"}")).unwrap();
    let ports = ports(
        FakeCreate::answering(vec![Created::Raw(raw)]),
        FakeExecutor::returning(Vec::new()),
        FakeFollowUp::answering(Vec::new()),
        FakeSearches::returning(Vec::new()),
        ids(&[]),
    );
    let result = dispatch(&ports).run(&call).await.unwrap();
    let handled = handled(result);
    let ResponsesMcpAnswer::Created(Created::Raw(_)) = handled.answer else {
        panic!("a non-Responses answer is returned unchanged");
    };
    assert_eq!(
        handled.diagnostics,
        vec![debug(String::from("Initial response"))]
    );
    assert_eq!(ports.create.calls().len(), 1);
    assert!(ports.executor.seen().is_empty());
    assert!(ports.follow_up.calls().is_empty());
    assert_eq!(ports.refetch.calls(), 0);
}

// the same guard on the follow-up answer skips the output items the refetched tools add (main.py:413)
#[tokio::test]
async fn gateway_mcp_follow_up_keeps_a_non_response_answer() {
    let call = auto_round_input(None);
    let initial = response(
        "resp_initial",
        r#"{"type":"function_call","id":"fc_1","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"Paris\"}","status":"completed"}"#,
    );
    let raw = RawValue::from_string(String::from("{\"id\":\"resp_raw\"}")).unwrap();
    let ports = ports(
        FakeCreate::answering(vec![stamped(initial), Created::Raw(raw)]),
        FakeExecutor::returning(vec![McpToolResult {
            tool_call_id: Some(String::from("call_1")),
            result: String::from("sunny"),
            name: Some(String::from("get_weather")),
        }]),
        FakeFollowUp::answering(Vec::new()),
        FakeSearches::returning(Vec::new()),
        ids(&[SHORT_ID, OTHER_ID]),
    );
    let result = dispatch(&ports).run(&call).await.unwrap();
    let handled = handled(result);
    let ResponsesMcpAnswer::Created(Created::Raw(_)) = handled.answer else {
        panic!("a non-Responses follow-up answer is returned unchanged");
    };
    assert_eq!(ports.create.calls().len(), 2);
    assert_eq!(ports.refetch.calls(), 0);
}

#[tokio::test]
async fn streaming_mcp_dispatch() {
    let call = streaming_input();
    let ports = streaming_ports();
    let result = dispatch(&ports).run(&call).await.unwrap();
    let handled = handled(result);
    let ResponsesMcpAnswer::Streaming(streaming) = handled.answer else {
        panic!("a streamed gateway call answers with the round's iterator");
    };
    check_streaming(&ports, &streaming, &handled.diagnostics);
}

fn streaming_input() -> ResponsesMcpDispatchInput {
    let tools = format!("[{AUTO_GATEWAY_TOOL}]");
    let mut call = input(
        Some(&tools),
        vec![tool("get_weather")],
        &[("weather", "litellm_proxy/mcp/weather")],
    );
    call.call.stream = Some(CallFlag(true));
    call
}

fn streaming_ports() -> Fakes {
    ports(
        FakeCreate::answering(Vec::new()),
        FakeExecutor::returning(Vec::new()),
        FakeFollowUp::answering(Vec::new()),
        FakeSearches::returning(Vec::new()),
        ids(&[SHORT_ID, OTHER_ID]),
    )
}

fn check_streaming(
    ports: &Fakes,
    streaming: &ResponsesMcpStreaming,
    diagnostics: &[DispatchDiagnostic],
) {
    assert!(ports.create.calls().is_empty());
    let sent = ports.provider.params();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].get("stream"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        sent[0].get("model"),
        Some(&JsonValue::Text(String::from(MODEL)))
    );
    assert!(matches!(
        sent[0].get("input"),
        Some(JsonValue::Text(text)) if text == "what is the weather"
    ));
    assert_eq!(streaming.round.mcp_tools_with_litellm_proxy.len(), 1);
    assert_eq!(streaming.round.mcp_discovery_events.len(), 3);
    let events = serde_json::to_string(&streaming.round.mcp_discovery_events).unwrap();
    assert!(events.contains(r#""server_label":"weather""#));
    assert!(events.contains(r#""name":"get_weather""#));
    assert_eq!(
        streaming.round.original_request_params.get("stream"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        diagnostics,
        &[debug(String::from("Created 3 MCP discovery events"))]
    );
    assert_eq!(
        ports.log.messages(),
        vec![
            (
                RoundLevel::Debug,
                String::from("Making LLM call with 1 tools")
            ),
            (
                RoundLevel::Warning,
                String::from("Got non-streaming response: ResponsesAPIResponse")
            ),
        ]
    );
}
