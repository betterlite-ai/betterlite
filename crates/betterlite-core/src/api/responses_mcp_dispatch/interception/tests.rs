#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::HiddenParams;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::vector_store_records::records::vector::{
    VectorStoreSearchResponse, VectorStoreSearchResult,
};
use betterlite_openai::response_input::ResponsesInput;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::de::DeserializeOwned;

use super::input::DispatchLogging;
use super::{DispatchInterception, NoFileSearch};
use crate::api::api_boundaries::ApiLimits;
use crate::api::responses_create::bridge::{Created, StampedResponse};
use crate::api::responses_create::interception::{
    CreateInterception, DispatchArgs, FileSearchArgs, Interception,
};
use crate::api::responses_file_search_loop::ports::{
    FollowUpRequest, ResponsesFollowUp, SearchRequest, VectorStoreSearches,
};
use crate::api::responses_file_search_loop::records::SearchAuthorization;
use crate::api::responses_mcp_discovery::records::DiscoverySettings;
use crate::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use crate::api::responses_mcp_discovery::{
    AllowedServersRequest, McpToolListing, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
};
use crate::api::responses_mcp_dispatch::GatewayCreate;
use crate::api::responses_mcp_dispatch::records::{DispatchCall, DispatchSettings};
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use crate::api::responses_mcp_selection::records::SelectionSettings;
use crate::api::responses_mcp_stream_loop::records::ToolExecutor;
use crate::api::responses_mcp_stream_round::error::StreamError;
use crate::api::responses_mcp_stream_round::log::NoLog;
use crate::api::responses_mcp_stream_round::provider::{
    InitialAnswer, InitialProvider, PayloadEvents, ProviderStream,
};
use crate::api::responses_provider_selection::ParameterMap;
use crate::api::responses_routes::interception::FILE_SEARCH_ENTRY;
use crate::api::responses_stream_driver::source::{PayloadSource, PrefetchedSource};
use crate::api::responses_tool_namespaces::values::Fields;

const GATEWAY_TOOL: &str = r#"{"type":"mcp","server_url":"litellm_proxy/mcp/weather","server_label":"weather","require_approval":"never"}"#;
const FILE_SEARCH_TOOL: &str = r#"{"type":"file_search","vector_store_ids":["vs_1"]}"#;
const FUNCTION_CALL: &str = r#"{"type":"function_call","id":"fc_1","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"Paris\"}","status":"completed"}"#;
const FILE_SEARCH_CALL: &str = r#"{"type":"function_call","id":"fc_fs","call_id":"call_fs","name":"litellm_file_search","arguments":"{\"queries\":[\"pricing\"]}","status":"completed"}"#;
const ADDED: &str = r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[]}}"#;
const COMPLETED: &str =
    r#"{"type":"response.completed","response":{"id":"resp_1","created_at":1,"output":[]}}"#;

type Events = Arc<Mutex<Vec<&'static str>>>;
type GatewayInterception = DispatchInterception<
    FakeCreate,
    FakeFollowUp,
    FakeSearches,
    FakeListing,
    FakePermissions,
    FakeRegistry,
    FakeCatalog,
>;

fn parse<T>(text: &str) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_str(text).unwrap()
}

fn record(events: &Events, name: &'static str) {
    events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(name);
}

fn seen(events: &Events) -> Vec<&'static str> {
    take(&mut *events.lock().unwrap_or_else(PoisonError::into_inner))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the scripted answer ran out")]
struct ScriptedFailure;

struct FakeCreate {
    events: Events,
    answers: Mutex<VecDeque<Created<()>>>,
}

#[async_trait]
impl GatewayCreate for FakeCreate {
    type Error = ScriptedFailure;

    async fn create(&self, _call: &DispatchCall) -> Result<Created<()>, ScriptedFailure> {
        record(&self.events, "create");
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .ok_or(ScriptedFailure)
    }
}

struct FakeExecutor {
    events: Events,
    results: Vec<McpToolResult>,
    contexts: Arc<Mutex<Vec<DispatchLogging>>>,
}

#[async_trait]
impl ToolExecutor for FakeExecutor {
    async fn execute_tools(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
    ) -> Result<Vec<McpToolResult>, ExecuteError> {
        record(&self.events, "execute");
        self.contexts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DispatchLogging {
                proxy_logging: input.context.proxy_logging,
                key_header_name: input.context.key_header_name.clone(),
                upstream_header_names: input.context.upstream_header_names.clone(),
            });
        Ok(self.results.clone())
    }
}

struct FakeListing {
    events: Events,
    tools: Vec<McpTool>,
    servers: Vec<MCPServer>,
}

#[async_trait]
impl McpToolListing for FakeListing {
    type Auth = UserAPIKeyAuth;
    type Error = ScriptedFailure;

    fn has_database(&self) -> bool {
        false
    }

    async fn list_tools(
        &self,
        _request: &ToolListingRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<McpTool>, ScriptedFailure> {
        record(&self.events, "list");
        Ok(self.tools.clone())
    }

    async fn allowed_servers(
        &self,
        _request: &AllowedServersRequest<'_, UserAPIKeyAuth>,
    ) -> Result<Vec<MCPServer>, ScriptedFailure> {
        Ok(self.servers.clone())
    }

    async fn lookup_toolset(
        &self,
        _request: &ToolsetLookupRequest<'_, UserAPIKeyAuth>,
    ) -> Result<ToolsetLookup, ScriptedFailure> {
        Ok(ToolsetLookup::Missing)
    }
}

struct FakePermissions;

#[async_trait]
impl ToolsetPermissionSource for FakePermissions {
    type Error = ScriptedFailure;

    async fn resolve_toolset_permissions(
        &self,
        _toolset_ids: &[String],
    ) -> Result<BTreeMap<String, Vec<String>>, ScriptedFailure> {
        Ok(BTreeMap::new())
    }
}

struct FakeRegistry {
    servers: Vec<MCPServer>,
}

impl McpServerRegistry for FakeRegistry {
    fn registered_servers(&self) -> Vec<MCPServer> {
        self.servers.clone()
    }
}

struct FakeCatalog;

#[async_trait]
impl ToolsetCatalog for FakeCatalog {
    type Error = ScriptedFailure;

    fn has_database(&self) -> bool {
        false
    }

    async fn toolset_by_name_cached(
        &self,
        _name: &str,
    ) -> Result<Option<MCPToolset>, ScriptedFailure> {
        Ok(None)
    }
}

struct FakeProvider {
    events: Events,
    answer: Mutex<Option<InitialAnswer>>,
}

#[async_trait]
impl InitialProvider for FakeProvider {
    async fn create_initial(&self, _params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        record(&self.events, "provider");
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

struct FakeFollowUp {
    events: Events,
    answers: Mutex<VecDeque<ResponsesApiResponse>>,
}

#[async_trait]
impl ResponsesFollowUp for FakeFollowUp {
    type Error = ScriptedFailure;

    async fn call(
        &self,
        _request: FollowUpRequest<'_>,
    ) -> Result<ResponsesApiResponse, ScriptedFailure> {
        record(&self.events, "call");
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        let answer = answers.pop_front();
        drop(answers);
        answer.ok_or(ScriptedFailure)
    }
}

struct FakeSearches {
    events: Events,
    results: Vec<VectorStoreSearchResult>,
}

#[async_trait]
impl VectorStoreSearches for FakeSearches {
    type Error = ScriptedFailure;

    async fn asearch(
        &self,
        request: SearchRequest<'_>,
    ) -> Result<VectorStoreSearchResponse, ScriptedFailure> {
        record(&self.events, "search");
        let query = request.query.to_owned();
        Ok(VectorStoreSearchResponse {
            data: Some(self.results.clone()),
            object: None,
            search_query: Some(query),
            extra: BTreeMap::new(),
        })
    }
}

struct Ports {
    events: Events,
    listing_tools: Vec<McpTool>,
    answers: Vec<Created<()>>,
    executor_results: Vec<McpToolResult>,
    provider: Option<InitialAnswer>,
    search_answers: Option<(Vec<ResponsesApiResponse>, Vec<VectorStoreSearchResult>)>,
    logging: DispatchLogging,
    contexts: Arc<Mutex<Vec<DispatchLogging>>>,
}

impl Ports {
    fn empty(events: &Events) -> Self {
        Self {
            events: Arc::clone(events),
            listing_tools: Vec::new(),
            answers: Vec::new(),
            executor_results: Vec::new(),
            provider: None,
            search_answers: None,
            logging: DispatchLogging::default(),
            contexts: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

fn gateway_ports(events: &Events, answers: Vec<Created<()>>, results: Vec<McpToolResult>) -> Ports {
    Ports {
        listing_tools: vec![tool("get_weather")],
        answers,
        executor_results: results,
        ..Ports::empty(events)
    }
}

fn build(ports: Ports) -> GatewayInterception {
    let events = Arc::clone(&ports.events);
    let provider: Arc<dyn InitialProvider> = Arc::new(FakeProvider {
        events: Arc::clone(&events),
        answer: Mutex::new(ports.provider),
    });
    let executor: Arc<dyn ToolExecutor> = Arc::new(FakeExecutor {
        events: Arc::clone(&events),
        results: ports.executor_results,
        contexts: Arc::clone(&ports.contexts),
    });
    let search = ports
        .search_answers
        .map(|answers| search_pair(&events, answers));
    GatewayInterception {
        create: FakeCreate {
            events: Arc::clone(&events),
            answers: Mutex::new(VecDeque::from(ports.answers)),
        },
        search,
        discovery: discovery(&events, ports.listing_tools),
        toolsets: FakeCatalog,
        executor,
        provider,
        round_log: Arc::new(NoLog),
        ids: Arc::new(|| String::from("0123456789abcdef")),
        clock: Arc::new(|| Decimal::from(1_700_000_000_i64)),
        limits: ApiLimits::default(),
        settings: DispatchSettings {
            client_side_auth_header_name: String::from("x-mcp-auth"),
        },
        proxy_logging: ports.logging.proxy_logging,
        key_header_name: ports.logging.key_header_name,
        upstream_header_names: ports.logging.upstream_header_names,
        timeout: Duration::from_secs(5),
    }
}

fn search_pair(
    events: &Events,
    answers: (Vec<ResponsesApiResponse>, Vec<VectorStoreSearchResult>),
) -> (FakeFollowUp, FakeSearches) {
    let (responses, results) = answers;
    (
        FakeFollowUp {
            events: Arc::clone(events),
            answers: Mutex::new(VecDeque::from(responses)),
        },
        FakeSearches {
            events: Arc::clone(events),
            results,
        },
    )
}

fn discovery(
    events: &Events,
    tools: Vec<McpTool>,
) -> ResponsesMcpDiscovery<FakeListing, FakePermissions, FakeRegistry> {
    ResponsesMcpDiscovery::new(
        FakeListing {
            events: Arc::clone(events),
            tools,
            servers: vec![server()],
        },
        FakePermissions,
        FakeRegistry {
            servers: vec![server()],
        },
        DiscoverySettings {
            header_name: String::from("x-mcp-auth"),
            tags: SelectionSettings::default(),
        },
        ApiLimits::default(),
    )
}

fn server() -> MCPServer {
    parse(
        r#"{"server_id":"id-weather","name":"Weather","server_name":"weather","transport":"http"}"#,
    )
}

fn tool(name: &str) -> McpTool {
    McpTool {
        name: String::from(name),
        description: Some(String::from("a lookup")),
        input_schema: Some(parse(r#"{"type":"object"}"#)),
        extra: Object::new(),
    }
}

fn response(id: &str, output: &str) -> ResponsesApiResponse {
    parse(&format!(
        r#"{{"id":"{id}","created_at":1700000000,"model":"gpt-5","status":"completed","output":[{output}]}}"#
    ))
}

fn message_output(text: &str) -> String {
    format!(
        r#"{{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{{"type":"output_text","text":"{text}","annotations":[]}}]}}"#
    )
}

fn stamped(answer: ResponsesApiResponse) -> Created<()> {
    Created::Responses(Box::new(StampedResponse {
        response: answer,
        hidden: HiddenParams::new(),
    }))
}

fn tool_result() -> McpToolResult {
    McpToolResult {
        tool_call_id: Some(String::from("call_1")),
        result: String::from("sunny"),
        name: Some(String::from("get_weather")),
    }
}

struct Call {
    input: ResponsesInput,
    model: String,
    tools: Option<Vec<JsonValue>>,
    kwargs: ParameterMap,
    stream: Option<bool>,
}

impl Call {
    fn args(&self) -> DispatchArgs<'_> {
        DispatchArgs {
            model: &self.model,
            input: &self.input,
            include: None,
            instructions: None,
            max_output_tokens: None,
            prompt: None,
            metadata: None,
            parallel_tool_calls: None,
            previous_response_id: None,
            reasoning: None,
            store: None,
            background: None,
            stream: self.stream,
            temperature: None,
            text: None,
            tool_choice: None,
            tools: self.tools.as_deref(),
            top_p: None,
            truncation: None,
            user: None,
            extra_headers: None,
            extra_query: None,
            extra_body: None,
            timeout: None,
            custom_llm_provider: None,
            kwargs: &self.kwargs,
            is_async: true,
        }
    }

    fn file_search_args(&self) -> FileSearchArgs<'_> {
        FileSearchArgs {
            call: self.args(),
            service_tier: None,
            safety_identifier: None,
            text_format: None,
            allowed_openai_params: None,
            use_chat_completions_api: false,
        }
    }
}

fn call_with(tools: Option<String>, stream: Option<bool>) -> Call {
    Call {
        input: ResponsesInput::Text(String::from("what is the weather")),
        model: String::from("gpt-5"),
        tools: tools.map(|text| parse(&text)),
        kwargs: ParameterMap::new(),
        stream,
    }
}

fn gateway_call(stream: Option<bool>) -> Call {
    call_with(Some(format!("[{GATEWAY_TOOL}]")), stream)
}

#[tokio::test]
async fn gateway_round_in_order() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let answers = vec![
        stamped(response("resp_initial", FUNCTION_CALL)),
        stamped(response("resp_final", &message_output("sunny"))),
    ];
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let ports = Ports {
        logging: DispatchLogging {
            proxy_logging: true,
            key_header_name: Some(String::from("x-litellm-key")),
            upstream_header_names: vec![String::from("x-upstream")],
        },
        contexts: Arc::clone(&contexts),
        ..gateway_ports(&events, answers, vec![tool_result()])
    };
    let interception = build(ports);
    let call = gateway_call(None);
    let args = call.args();
    let Interception::Handled(created) = interception.mcp(&args, ()).await.unwrap() else {
        panic!("a gateway call is handled");
    };
    let Created::Responses(answer) = *created else {
        panic!("a finished gateway call answers with a response");
    };
    assert_eq!(answer.response.id, "resp_final");
    assert_eq!(answer.response.output.len(), 3);
    let recorded = take(&mut *contexts.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(
        recorded,
        vec![DispatchLogging {
            proxy_logging: true,
            key_header_name: Some(String::from("x-litellm-key")),
            upstream_header_names: vec![String::from("x-upstream")],
        }]
    );
    assert_eq!(
        seen(&events),
        vec!["list", "create", "execute", "create", "list"]
    );
}

#[tokio::test]
async fn gateway_without_tool_calls() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let answers = vec![stamped(response("resp_plain", &message_output("hello")))];
    let interception = build(gateway_ports(&events, answers, Vec::new()));
    let call = gateway_call(None);
    let args = call.args();
    let Interception::Handled(created) = interception.mcp(&args, ()).await.unwrap() else {
        panic!("a gateway call is handled");
    };
    let Created::Responses(answer) = *created else {
        panic!("a plain answer comes back unchanged");
    };
    assert_eq!(answer.response.id, "resp_plain");
    assert_eq!(seen(&events), vec!["list", "create"]);
}

#[tokio::test]
async fn broken_auth_fails_the_round() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let mut call = gateway_call(None);
    call.kwargs.insert(
        String::from("user_api_key_auth"),
        JsonValue::Text(String::from("not a key")),
    );
    let args = call.args();
    let interception = build(gateway_ports(&events, Vec::new(), Vec::new()));
    let Err(failure) = interception.mcp(&args, ()).await else {
        panic!("the round must fail before any port runs");
    };
    assert!(!failure.message.is_empty());
    assert!(seen(&events).is_empty());
}

#[tokio::test]
async fn broken_bucket_auth_fails_the_round() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let mut call = gateway_call(None);
    call.kwargs.insert(
        String::from("litellm_metadata"),
        parse(r#"{"user_api_key_auth":"not a key"}"#),
    );
    let args = call.args();
    let interception = build(gateway_ports(&events, Vec::new(), Vec::new()));
    let Err(failure) = interception.mcp(&args, ()).await else {
        panic!("the round must fail before any port runs");
    };
    assert!(!failure.message.is_empty());
    assert!(seen(&events).is_empty());
}

#[tokio::test]
async fn broken_guardrail_metadata_fails_the_round() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let mut call = gateway_call(None);
    call.kwargs.insert(
        String::from("litellm_metadata"),
        parse(r#"{"guardrails":"not a list"}"#),
    );
    let interception = build(gateway_ports(&events, Vec::new(), Vec::new()));
    let args = call.args();
    let Err(failure) = interception.mcp(&args, ()).await else {
        panic!("the round must fail before any port runs");
    };
    assert!(failure.message.contains("litellm_metadata.guardrails"));
    assert!(seen(&events).is_empty());
}

fn provider_stream() -> InitialAnswer {
    InitialAnswer::Stream(ProviderStream {
        stream: Box::new(PayloadEvents {
            source: Box::new(PrefetchedSource::new(vec![
                Ok(ADDED.as_bytes().to_vec()),
                Ok(COMPLETED.as_bytes().to_vec()),
            ])),
        }),
        model: Some(String::from("gpt-5")),
        litellm_metadata: None,
        custom_llm_provider: None,
        label: String::from("ResponsesAPIStreamingIterator"),
    })
}

async fn pull_kinds(mut source: Box<dyn PayloadSource>) -> Vec<String> {
    let mut kinds = Vec::new();
    while let Some(payload) = source.next_payload().await {
        let bytes = payload.unwrap();
        let value: JsonValue = serde_json::from_slice(&bytes).unwrap();
        let JsonValue::Object(fields) = value else {
            panic!("every payload is an event object");
        };
        let Some(JsonValue::Text(kind)) = fields.get("type") else {
            panic!("every payload names its type");
        };
        kinds.push(kind.clone());
    }
    kinds
}

#[tokio::test]
async fn stream_answer_is_live() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let ports = Ports {
        provider: Some(provider_stream()),
        ..gateway_ports(&events, Vec::new(), Vec::new())
    };
    let interception = build(ports);
    let call = gateway_call(Some(true));
    let args = call.args();
    let Interception::Handled(created) = interception.mcp(&args, ()).await.unwrap() else {
        panic!("a streamed gateway call is handled");
    };
    let Created::Live(live) = *created else {
        panic!("a streamed gateway call answers with a live body");
    };
    let streamed = *live;
    assert_eq!(streamed.setup.model, "gpt-5");
    assert!(streamed.setup.litellm_metadata.is_none());
    let kinds = pull_kinds(streamed.source).await;
    assert_eq!(
        kinds,
        vec![
            String::from("response.output_item.added"),
            String::from("response.mcp_list_tools.in_progress"),
            String::from("response.mcp_list_tools.completed"),
            String::from("response.output_item.done"),
            String::from("response.completed"),
        ]
    );
    assert_eq!(seen(&events), vec!["list", "provider"]);
}

#[rstest]
#[case::litellm_proxy(Some(r#"{"type":"mcp","server_url":"litellm_proxy"}"#), true)]
#[case::litellm_proxy_path(Some(r#"{"type":"mcp","server_url":"litellm_proxy/mcp/alpha"}"#), true)]
#[case::full_proxy_path(
    Some(r#"{"type":"mcp","server_url":"https://host.example/mcp/alpha"}"#),
    true
)]
#[case::function_tool(Some(r#"{"type":"function","name":"lookup"}"#), false)]
#[case::other_host(
    Some(r#"{"type":"mcp","server_url":"https://host.example/other"}"#),
    false
)]
#[case::nested_path(
    Some(r#"{"type":"mcp","server_url":"https://host.example/mcp/alpha/sub"}"#),
    false
)]
#[case::no_tools(None, false)]
#[tokio::test]
async fn gateway_predicate(#[case] tool_json: Option<&str>, #[case] expected: bool) {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let interception = build(Ports::empty(&events));
    let tools = tool_json.map(|text| vec![parse::<JsonValue>(text)]);
    let requested = <GatewayInterception as CreateInterception<()>>::mcp_requested(
        &interception,
        tools.as_deref(),
    );
    assert_eq!(requested, expected);
    assert!(seen(&events).is_empty());
}

#[tokio::test]
async fn file_search_without_ports() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let interception = build(Ports::empty(&events));
    let call = call_with(Some(format!("[{FILE_SEARCH_TOOL}]")), None);
    let args = call.file_search_args();
    let Err(failure) = interception.file_search(&args, ()).await else {
        panic!("a file search without a pair must refuse");
    };
    assert_eq!(failure.message, FILE_SEARCH_ENTRY);
    assert!(seen(&events).is_empty());
}

#[tokio::test]
async fn no_file_search_refuses() {
    let pair = NoFileSearch;
    let input = Json::Null;
    let kwargs: Fields = Fields::new();
    let request = FollowUpRequest {
        input: &input,
        model: "gpt-5",
        tools: None,
        kwargs: &kwargs,
        internal: false,
    };
    let Err(follow_failure) = pair.call(request).await else {
        panic!("a pair without an emulated loop must refuse the follow-up");
    };
    assert_eq!(follow_failure.message, FILE_SEARCH_ENTRY);
    let authorization = SearchAuthorization::default();
    let search = SearchRequest {
        vector_store_id: "vs_1",
        query: "pricing",
        authorization: &authorization,
    };
    let Err(search_failure) = pair.asearch(search).await else {
        panic!("a pair without an emulated loop must refuse the search");
    };
    assert_eq!(search_failure.message, FILE_SEARCH_ENTRY);
}

#[tokio::test]
async fn file_search_with_ports() {
    let events: Events = Arc::new(Mutex::new(Vec::new()));
    let answers = vec![
        response("resp_first", FILE_SEARCH_CALL),
        response("resp_final", &message_output("around $20")),
    ];
    let results = vec![parse::<VectorStoreSearchResult>(
        r#"{"file_id":"file_1","filename":"pricing.md","content":[{"type":"text","text":"$20 per seat"}]}"#,
    )];
    let ports = Ports {
        search_answers: Some((answers, results)),
        ..Ports::empty(&events)
    };
    let interception = build(ports);
    let call = call_with(Some(format!("[{FILE_SEARCH_TOOL}]")), None);
    let args = call.file_search_args();
    let Interception::Handled(created) = interception.file_search(&args, ()).await.unwrap() else {
        panic!("the emulated file search is handled");
    };
    let Created::Responses(answer) = *created else {
        panic!("the emulated file search answers with a response");
    };
    assert_eq!(answer.response.id, "resp_final");
    assert_eq!(seen(&events), vec!["call", "search", "call"]);
}
