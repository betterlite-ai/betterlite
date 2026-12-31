#![cfg(test)]
mod access;
mod fixture;
mod logging;
use super::listing::{effective, raw};
use crate::app::mcp::state::McpState;
use crate::routes::chat::call_hooks::tests::json;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};
use betterlite_core::api::{
    responses_mcp_discovery::McpToolListing,
    responses_mcp_execute::{
        McpToolExecution as _,
        logging::{ExecutionLog as _, LogRequest},
    },
    responses_mcp_selection::{
        permissions::apply_toolset_permissions, ports::ToolsetPermissionSource as _,
        records::McpPermissionContext,
    },
};
use betterlite_server_mcp::mcp::{
    ops_listing::scope::Scope as _, tool_precheck::checks::KeyTeamToolAccess as _,
};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use self::fixture::{TERMINAL_PROVIDER_FIELDS, model_reply};
use super::{MCPServer, McpLlmTools};
use crate::state::shared::Shared;
use crate::{
    app::start,
    failure_hook::hook::FailureHookInput,
    guardrails::{
        callback_caps::errors::{HttpException, ProxyHookError},
        pre_call_hook::prompt::PromptTemplates,
    },
    proxy_logging::{
        ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall},
        state::callbacks::install_hooks_service,
        testing::{RecordingProxyHooks, proxy_logging},
    },
    server::{application, chat_setup::chat_executor, shared_state::shared},
    state::{ServerState, logging_wiring},
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, response::Parts},
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::types::Config;
use betterlite_config::{loader::ConfigLoader, sections::settings::JsonValue};
use betterlite_core::api::{
    responses_mcp_discovery::{
        AllowedServersRequest, ToolListingRequest, ToolsetLookup, ToolsetLookupRequest,
    },
    responses_mcp_selection::ports::{McpServerRegistry as _, ToolsetCatalog},
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_openai::{openai_base_config::Object as JsonMap, stream::SseParser};
use futures_util::future::BoxFuture;
use rand::{SeedableRng as _, rngs::StdRng};
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::{MaybeSendFuture, RequestContext},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use std::sync::{Arc, Mutex};
use std::{
    collections::BTreeMap,
    future::{Future, pending, ready},
    net::SocketAddr,
    time::Duration,
};
use tokio::net::TcpListener;
use tokio::task::{JoinSet, yield_now};
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    #[default]
    Success,
    BlockDescription,
    SlowTool,
    RateLimit,
    Revoke,
    Fingerprint,
}

#[derive(Default)]
struct Record {
    actions: Mutex<Vec<&'static str>>,
    requests: Mutex<Vec<JsonValue>>,
    scenario: Scenario,
}
struct Echo(Arc<Record>);
impl ServerHandler for Echo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> + MaybeSendFuture + '_ {
        self.0.actions.lock().unwrap().push("list");
        let mut schema = JsonObject::new();
        schema.insert("type".to_owned(), json!("object"));
        ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "echo",
            "Say hello",
            schema,
        )])))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        assert_eq!(request.name, "echo");
        self.0.actions.lock().unwrap().push("call");
        if self.0.scenario == Scenario::SlowTool {
            sleep(Duration::from_secs(5)).await;
        }
        Ok(CallToolResponse::from(CallToolResult::success(vec![
            ContentBlock::text("orchid"),
        ])))
    }
}
async fn remove_servers(servers: &SharedRegistry) {
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *servers.write().await = ServerRegistry::new(settings, Vec::new(), Vec::new());
}

fn upstream_routes(record: &Arc<Record>, servers: SharedRegistry) -> Router {
    let echo = Arc::clone(record);
    let service: StreamableHttpService<Echo, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Echo(Arc::clone(&echo))),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let capture = Arc::clone(record);
    let model = post(move |Json(body): Json<JsonValue>| async move {
        capture.actions.lock().unwrap().push("model");
        let first = capture.requests.lock().unwrap().is_empty();
        if capture.scenario == Scenario::Revoke && !first {
            remove_servers(&servers).await;
        }
        let mut reply = if capture.scenario == Scenario::RateLimit && !first {
            (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"error":{"type":"requests","message":"slow down","code":"429"}})),
            )
                .into_response()
        } else {
            model_reply(&body, first)
        };
        if capture.scenario == Scenario::Fingerprint && first {
            reply = fingerprinted(reply).await;
        }
        let remaining = if first { "17" } else { "16" };
        reply
            .headers_mut()
            .insert("x-ratelimit-remaining-requests", remaining.parse().unwrap());
        capture.requests.lock().unwrap().push(body);
        reply
    });
    Router::new()
        .nest_service("/mcp", service)
        .route("/v1/messages", post(|Json(body): Json<JsonValue>| async move {
            assert_eq!(body["mcp_servers"][0]["url"], "https://external.example/mcp/foreign");
            Json(json!({"id":"msg_external","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"anthropic answer"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}))
        }))
        .route("/chat/completions", model.clone())
        .route("/responses", model)
}
fn gateway_config(addr: SocketAddr, record: &Record) -> Config {
    let mut source = format!(
        "model_list:
  - model_name: mcp-model
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{addr}', api_key: sk-provider}}
  - model_name: other-model
    litellm_params: {{model: anthropic/claude-3-haiku-20240307, api_base: 'http://{addr}', api_key: sk-provider}}
general_settings:
  master_key: sk-master
  mcp_client_side_auth_header_name: x-company-credential
mcp_servers:
  alpha:
    server_id: alpha
    transport: http
    url: 'http://{addr}/mcp'
    available_on_public_internet: true
    allow_all_keys: false
"
    );
    if record.scenario == Scenario::BlockDescription {
        source.push_str(
            "guardrails:
  - guardrail_name: filter
    litellm_params:
      guardrail: litellm_content_filter
      mode: pre_mcp_call
      default_on: true
      blocked_words: [{keyword: hello, action: BLOCK}]
",
        );
    }
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap()
}
async fn register_alpha(values: &Shared, addr: SocketAddr, record: &Record) {
    let mut servers = json!({"alpha":{"server_id":"alpha","transport":"http","available_on_public_internet":true,"allow_all_keys":false,"extra_headers":["x-extra"],"max_concurrent_requests":1}});
    servers["alpha"]["url"] = JsonValue::from(format!("http://{addr}/mcp"));
    if record.scenario == Scenario::SlowTool {
        servers["alpha"]["timeout"] = json!(1.0);
    }
    values
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    // Let config loading finish before the application installs its live lister.
    timeout(Duration::from_secs(30), async {
        while !values.mcp_registry.parts.tasks.is_empty() {
            yield_now().await;
        }
    })
    .await
    .unwrap();
}
async fn await_index(state: &ServerState, record: &Record) {
    // The REST mount indexes tool owners at startup. Count only request-time discovery.
    let registry = &state.shared.mcp_registry;
    if registry.lister.lister.get().is_some() {
        timeout(Duration::from_secs(30), async {
            while !registry.owners.read().unwrap().mapping.contains_key("echo") {
                yield_now().await;
            }
        })
        .await
        .unwrap();
        record.actions.lock().unwrap().clear();
    }
}
async fn boot(record: &Arc<Record>, tasks: &mut JoinSet<()>) -> (Router, Arc<ServerState>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = gateway_config(addr, record);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let values = shared(
        Arc::clone(&chat.model_cost),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let upstream = upstream_routes(record, Arc::clone(&values.mcp_registry.servers));
    tasks.spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    register_alpha(&values, addr, record).await;
    let (app, state) = application(&config, chat, Arc::new(values), &TaskTracker::new())
        .await
        .unwrap();
    if record.scenario == Scenario::BlockDescription {
        use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
        start_from_config(
            &state.shared.guardrails.runtime,
            &config.sections.guardrail_params,
        )
        .await
        .unwrap();
    }
    start(&state).await.unwrap();
    await_index(&state, record).await;
    (app, state)
}

async fn shutdown(state: &Arc<ServerState>, tasks: &mut JoinSet<()>) {
    let wiring = logging_wiring::Slot::wiring(state).unwrap();
    wiring.pipeline.stop().await;
    tasks.shutdown().await;
}

struct CheckedHooks(Arc<RecordingProxyHooks>);
impl ProxyHooks for CheckedHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        self.0.pre_call_hook(call)
    }
    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        self.0.during_call_hook(call)
    }
    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.0.post_call_success_hook(call)
    }
    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        for field in ["metadata", "proxy_server_request"] {
            let headers = input.request_data[field]["headers"].as_object().unwrap();
            assert_eq!(headers["x-visible"], "kept");
            assert!(
                !headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case("x-company-credential"))
            );
            assert!(!headers.values().any(|value| value == "private-value"));
        }
        self.0.post_call_failure_hook(input)
    }
    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        self.0.post_call_response_headers_hook(call)
    }
    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.0.set_prompt_templates(templates);
    }
}

async fn exchange(path: &str, stream: bool, record: &Arc<Record>) -> String {
    let mut tasks = JoinSet::new();
    let (app, state) = boot(record, &mut tasks).await;
    let recorded = proxy_logging().unwrap();
    if record.scenario == Scenario::SlowTool {
        install_hooks_service(
            &state.shared.proxy_logging,
            Arc::new(CheckedHooks(Arc::clone(&recorded.hooks))),
        );
    }
    let mut data = json!({"model":"mcp-model","tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]});
    data["stream"] = JsonValue::Bool(stream);
    if record.scenario == Scenario::SlowTool {
        data["tools"][0]["headers"] =
            json!({"X-Company-Credential":"private-value", "x-visible":"kept"});
    }
    if path.ends_with("responses") {
        data["tools"][0]["server_url"] = json!("https://gateway.example/mcp/alpha");
        data["input"] = json!("go");
    } else {
        data["messages"] = json!([{"role":"user","content":"go"}]);
    }
    let (status, body) = post_gateway(app, path, &data).await;
    shutdown(&state, &mut tasks).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    check_exchange(record, &recorded.hooks, &body);
    body
}

fn check_exchange(record: &Record, hooks: &RecordingProxyHooks, body: &str) {
    let requests = record.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "{body}");
    assert!(
        requests.first().unwrap()["tools"]
            .to_string()
            .contains("alpha-echo")
    );
    let follow = requests.last().unwrap().to_string();
    assert!(!follow.contains("_skip_mcp_handler"));
    let expected = if record.scenario == Scenario::SlowTool {
        assert_eq!(hooks.calls().failures, 1);
        assert_eq!(
            hooks.handed_failures().first().unwrap().route.as_deref(),
            Some("/responses/mcp/call_tool")
        );
        "Tool call failed: MCP call failed with HTTP status 504"
    } else {
        "orchid"
    };
    assert!(follow.contains(expected), "{follow}");
}

const CHAT_ACTIONS: [&str; 5] = ["list", "model", "call", "list", "model"];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_auto_executes() {
    let record = Arc::default();
    let body = exchange("/v1/chat/completions", false, &record).await;
    assert!(body.contains("finished") && body.contains("mcp_call_results"));
    assert_eq!(*record.actions.lock().unwrap(), CHAT_ACTIONS);
}

// The first provider event gets different root and nested fingerprints, so the client sees which one wins.
async fn fingerprinted(reply: Response) -> Response {
    let bytes = to_bytes(reply.into_body(), 0x0010_0000).await.unwrap();
    let mut events = SseParser::default().push(&bytes).unwrap();
    let mut event: JsonValue = serde_json::from_slice(&events[0]).unwrap();
    event["system_fingerprint"] = json!("fp_root");
    event["provider_specific_fields"]["system_fingerprint"] = json!("fp_nested");
    events[0] = serde_json::to_vec(&event).unwrap();
    let joined = events.join(b"\n\ndata: ".as_slice());
    let body = [b"data: ".as_slice(), joined.as_slice(), b"\n\n".as_slice()].concat();
    ([("content-type", "text/event-stream")], body).into_response()
}

fn terminal_citations(_first: &JsonValue, end: &JsonValue, _events: &[JsonValue]) {
    assert_eq!(end["citations"], json!(["source"]));
    assert_eq!(
        end["citations"],
        end["provider_specific_fields"]["citations"]
    );
}

fn tool_citations(first: &JsonValue, _end: &JsonValue, _events: &[JsonValue]) {
    let nested = &first["provider_specific_fields"];
    assert_eq!(nested["citations"], json!(["first"]));
    assert!(first.get("citations").is_none());
    assert_eq!(first["system_fingerprint"], "fp_root");
    assert_eq!(nested["system_fingerprint"], "fp_nested");
}

fn public_hidden_params(first: &JsonValue, end: &JsonValue, events: &[JsonValue]) {
    assert_eq!(end["hidden_params"], json!({}));
    assert_eq!(end["provider_specific_fields"]["hidden_params"], json!({}));
    assert!(first.get("hidden_params").is_none());
    let text = serde_json::to_string(events).unwrap();
    assert!(!text.contains("_hidden_params") && !text.contains("model_id"));
}

fn provider_identity(first: &JsonValue, end: &JsonValue, _events: &[JsonValue]) {
    assert_eq!(first["id"], "chatcmpl-model");
    assert_eq!(first["created"], 1_700_000_000_u64);
    assert_eq!(end["id"], "provider-id");
    assert_eq!(end["created"], 1_700_000_001_u64);
}

type StreamCheck = fn(&JsonValue, &JsonValue, &[JsonValue]);

#[rstest]
#[case::terminal_citations(Scenario::Success, terminal_citations)]
#[case::tool_citations(Scenario::Fingerprint, tool_citations)]
#[case::public_hidden_params(Scenario::Success, public_hidden_params)]
#[case::provider_identity(Scenario::Success, provider_identity)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_auto_streams(#[case] scenario: Scenario, #[case] check: StreamCheck) {
    let record = Arc::new(Record {
        actions: Mutex::default(),
        requests: Mutex::default(),
        scenario,
    });
    let body = exchange("/v1/chat/completions", true, &record).await;
    let raw = SseParser::default().push(body.as_bytes()).unwrap();
    let (done, data) = raw.split_last().unwrap();
    assert_eq!(done.as_slice(), b"[DONE]");
    let parsed = data.iter().map(|item| serde_json::from_slice(item));
    let events: Vec<JsonValue> = parsed.collect::<Result<_, _>>().unwrap();
    let first = events.first().unwrap();
    let tools = &first["choices"][0]["delta"]["provider_specific_fields"]["mcp_list_tools"];
    assert_eq!(tools[0]["function"]["name"], "alpha-echo");
    let end = &events[1];
    let provider_fields: JsonValue = serde_json::from_str(TERMINAL_PROVIDER_FIELDS).unwrap();
    assert_eq!(end["provider_specific_fields"], provider_fields);
    assert_eq!(end["choices"][0]["finish_reason"], "tool_calls");
    let fields = &end["choices"][0]["delta"]["provider_specific_fields"];
    assert_eq!(fields["mcp_tool_calls"][0]["id"], "call_1");
    assert_eq!(fields["mcp_call_results"][0]["tool_call_id"], "call_1");
    assert!(body.contains("finished"));
    let later = serde_json::to_string(&events[2..]).unwrap();
    assert!(!later.contains("mcp_list_tools"));
    assert_eq!(*record.actions.lock().unwrap(), CHAT_ACTIONS);
    check(first, end, &events);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_dispatch_reaches_tool() {
    let record = Arc::default();
    let body = exchange("/v1/responses", false, &record).await;
    assert!(body.contains("finished"));
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "list", "model", "list"]
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_dispatch_streams() {
    let record = Arc::default();
    let body = exchange("/responses", true, &record).await;
    assert!(
        body.contains("response.completed") && body.contains("finished"),
        "{body}"
    );
    assert!(
        record
            .actions
            .lock()
            .unwrap()
            .starts_with(&["list", "model", "call", "list", "model"])
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_tool_failure() {
    let record = Arc::new(Record {
        actions: Mutex::default(),
        requests: Mutex::default(),
        scenario: Scenario::SlowTool,
    });
    let body = exchange("/v1/chat/completions", false, &record).await;
    assert!(body.contains("finished"));
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "model"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn selection_waits_for_registry() {
    use futures_util::FutureExt as _;
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    let area = McpState::shared(&state);
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    let writer = area.core.registry.servers.write().await;
    let mut read = Box::pin(ports.snapshot(&area));
    assert!(read.as_mut().now_or_never().is_none());
    drop(writer);
    read.await;
    let held = area.core.registry.servers.write().await;
    let registered = ports.registered_servers();
    assert_eq!(registered.first().unwrap().fields.name, "alpha");
    drop(held);
    shutdown(&state, &mut tasks).await;
}

async fn gateway_reply(app: Router, request: Request<Body>) -> (Parts, String) {
    timeout(Duration::from_secs(30), async {
        let response = app.oneshot(request).await.unwrap();
        let (head, stream) = response.into_parts();
        let bytes = to_bytes(stream, 0x0010_0000).await.unwrap();
        (head, String::from_utf8(bytes.to_vec()).unwrap())
    })
    .await
    .unwrap()
}

async fn post_gateway(app: Router, path: &str, data: &JsonValue) -> (StatusCode, String) {
    let request = Request::post(path)
        .header("authorization", "Bearer sk-master")
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap();
    let (head, body) = gateway_reply(app, request).await;
    if path.ends_with("chat/completions")
        && head.status == StatusCode::OK
        && data["stream"].is_boolean()
    {
        let expected = if data["stream"] == true || data["tools"][0]["require_approval"] != "never"
        {
            "17"
        } else {
            "16"
        };
        assert_eq!(head.headers["x-ratelimit-remaining-requests"], expected);
    }
    (head.status, body)
}

async fn manual(
    chat: &str,
    stream: bool,
    allowed: Option<&str>,
) -> (StatusCode, String, Vec<&'static str>) {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let mut data = json!({
        "model":"mcp-model", "messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","server_url":null}]
    });
    data["stream"] = JsonValue::Bool(stream);
    data["tools"][0]["server_url"] = JsonValue::from(chat);
    if let Some(name) = allowed {
        data["tools"][0]["allowed_tools"] = serde_json::to_value([name]).unwrap();
    }
    let (status, body) = post_gateway(app, "/v1/chat/completions", &data).await;
    shutdown(&state, &mut tasks).await;
    let actions = record.actions.lock().unwrap().clone();
    (status, body, actions)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_requires_approval() {
    let (status, body, actions) = manual("litellm_proxy/mcp/alpha", false, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(actions, ["list", "model"]);
    assert!(
        body.contains("mcp_list_tools") && body.contains("call_1"),
        "{body}"
    );
    assert!(!body.contains("mcp_call_results"));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_requires_approval() {
    let (status, body, actions) = manual("litellm_proxy", true, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(actions, ["list", "model"]);
    assert!(body.contains("mcp_list_tools"), "{body}");
    assert!(body.trim_end().ends_with("data: [DONE]"), "{body}");
    assert!(!body.contains("mcp_call_results"));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_unknown_server() {
    let (status, body, actions) = manual("litellm_proxy/mcp/missing", false, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(actions.is_empty());
    assert!(body.contains("missing"), "{body}");
}

fn caller(source: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_str(source).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

async fn toolset_fixture(server: &str) -> (ReplicaPair, Arc<ServerState>) {
    let pair = ReplicaPair::open().await;
    pair.seed(&format!(
        r#"
        INSERT INTO "LiteLLM_MCPToolsetTable" (toolset_id, toolset_name, tools)
        VALUES ('kit-id', 'kit', '[{{"server_id":"{server}","tool_name":"echo"}}]'::jsonb);
    "#,
    ))
    .await;
    let state = state_over(&empty_config(), Some(pair.stores.clone()));
    (pair, state)
}

#[tokio::test]
async fn mixed_toolset_and_direct() {
    let (pair, state) = toolset_fixture("beta-id").await;
    let config = json!({
        "alpha":{"server_id":"d6067e63-d93f-46a1-9e45-7d7636db6875","transport":"http","url":"http://127.0.0.1:1/mcp","allow_all_keys":true},
        "beta":{"server_id":"beta-id","transport":"http","url":"http://127.0.0.1:2/mcp","allow_all_keys":true},
        "other":{"server_id":"other-id","transport":"http","url":"http://127.0.0.1:3/mcp","allow_all_keys":true}
    });
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&config, None)
        .await
        .unwrap();
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    ports.snapshot(&McpState::shared(&state)).await;
    ports.key = Some(Arc::new(caller(r#"{"user_role":"proxy_admin"}"#)));
    let applied = apply_toolset_permissions(
        &ports,
        &[String::from("kit-id")],
        &[String::from("alpha")],
        &McpPermissionContext::default(),
    )
    .await;
    assert!(applied.applied);
    let input = AllowedServersRequest {
        auth: ports.key.as_deref(),
        permissions: applied.context.as_ref(),
        servers: None,
    };
    let mut allowed = ports.allowed_servers(&input).await.unwrap();
    allowed.sort_unstable_by(|left, right| left.fields.name.cmp(&right.fields.name));
    let [alpha, beta] = allowed.as_slice() else {
        panic!("expected exactly the directly named server and the toolset server")
    };
    let direct = config["alpha"]["server_id"].as_str().unwrap();
    assert_eq!(alpha.fields.server_id, direct);
    assert_eq!(beta.fields.server_id, "beta-id");
    Box::pin(assert_mixed_grants(&ports, &input, alpha, beta)).await;
    pair.close().await;
}

async fn assert_mixed_grants(
    ports: &McpLlmTools,
    input: &AllowedServersRequest<'_, UserAPIKeyAuth>,
    alpha: &MCPServer,
    beta: &MCPServer,
) {
    let services = ports.services().unwrap();
    let auth = effective(&services, input.auth, input.permissions)
        .await
        .unwrap();
    let access = &services;
    assert!(access.tools(alpha, auth.as_ref()).await.unwrap().is_none());
    assert_eq!(
        access.tools(beta, auth.as_ref()).await.unwrap(),
        Some(vec![String::from("echo")])
    );
    let key = caller(
        r#"{"user_id":"member","object_permission":{"object_permission_id":"own","mcp_servers":["beta-id","other-id"],"mcp_tool_permissions":{"beta-id":["read"],"other-id":["read"]}}}"#,
    );
    let merged = effective(&services, Some(&key), input.permissions)
        .await
        .unwrap();
    let grants = serde_json::to_value(&merged).unwrap();
    let permissions = &grants["object_permission"]["mcp_tool_permissions"];
    assert_eq!(permissions["other-id"], json!(["read"]));
    access::assert_direct(ports, &key).await;
    assert_eq!(
        access.tools(beta, merged.as_ref()).await.unwrap(),
        Some(vec![String::from("echo"), String::from("read")])
    );
    assert_eq!(
        access.tools(beta, Some(&key)).await.unwrap(),
        Some(vec![String::from("read")])
    );
}

#[tokio::test]
async fn toolset_grants() {
    let (pair, state) = toolset_fixture("alpha").await;
    drop(McpState::shared(&state));
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    assert!(ToolsetCatalog::has_database(&ports));
    assert!(McpToolListing::has_database(&ports));
    let lookup = ToolsetLookupRequest {
        auth: None,
        name: "kit",
    };
    assert_eq!(
        ports.lookup_toolset(&lookup).await.unwrap(),
        ToolsetLookup::Denied
    );
    ports.key = Some(Arc::new(caller(
        r#"{"user_id":"viewer","user_role":"internal_user"}"#,
    )));
    assert_eq!(
        ports.lookup_toolset(&lookup).await.unwrap(),
        ToolsetLookup::Denied
    );
    ports.key = Some(Arc::new(caller(r#"{"user_role":"proxy_admin"}"#)));
    let name = String::from("kit-id");
    assert_eq!(
        ports.lookup_toolset(&lookup).await.unwrap(),
        ToolsetLookup::Found {
            toolset_id: name.clone()
        }
    );
    let grants = ports.resolve_toolset_permissions(&[name]).await.unwrap();
    assert_eq!(
        grants,
        BTreeMap::from([(String::from("alpha"), vec![String::from("echo")])])
    );
    pair.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registry_and_headers() {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (_app, state) = boot(&record, &mut tasks).await;
    let area = McpState::shared(&state);
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    let mut server = ports
        .get_mcp_server_by_name("alpha")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(server.fields.server_id, "alpha");
    let headers = BTreeMap::from([(String::from("x-extra"), String::from("per-key"))]);
    ports.snapshot(&area).await;
    assert_eq!(
        ports.scan.upstream_credential_names,
        ["x-extra", "x-company-credential"]
    );
    let secrets = raw(Some(&headers));
    let (key, value) = secrets.first().unwrap();
    assert_eq!(key, "x-extra");
    assert_eq!(value.expose_secret(), "per-key");
    server.fields.tool_name_to_display_name = Some(BTreeMap::from([(
        String::from("echo"),
        String::from("speak"),
    )]));
    assert_eq!(
        ports.resolve_display_name("speak", &server).await.unwrap(),
        "alpha-echo"
    );
    assert_tool_access(&ports, &area, &server).await;
    shutdown(&state, &mut tasks).await;
}

async fn assert_tool_access(ports: &McpLlmTools, area: &McpState, server: &MCPServer) {
    let registry = &area.core.registry;
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert(String::from("echo"), String::from("alpha"));
    let owner = ports
        .get_server_from_tool_name("echo")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owner.fields.server_id, "alpha");
    let auth = caller(
        r#"{"user_id":"member","object_permission":{"object_permission_id":"permissions","mcp_servers":["alpha"],"mcp_tool_permissions":{"alpha":["echo"]}}}"#,
    );
    let services = ports.services().unwrap();
    let scope = &services;
    assert_eq!(
        scope.tools(server, Some(&auth)).await.unwrap(),
        Some(vec![String::from("echo")])
    );
    assert!(
        services
            .is_tool_allowed_for_server("echo", "alpha", &auth)
            .await
            .unwrap()
    );
    assert!(
        !services
            .is_tool_allowed_for_server("other", "alpha", &auth)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn discovery_is_shared_across_calls() {
    let state = state_over(&empty_config(), None);
    let area = McpState::shared(&state);
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    ports.snapshot(&area).await;
    let first = ports.services().unwrap();
    let discovery = Arc::clone(&first.discovery);
    drop(first);
    let next = ports.services().unwrap();
    assert!(Arc::ptr_eq(&discovery, &next.discovery));
}

#[tokio::test]
async fn configured_tool_prefix() {
    let lookup = BTreeMap::from([
        ("MCP_TOOL_PREFIX_SEPARATOR".to_owned(), "__".to_owned()),
        (
            "LITELLM_USE_SHORT_MCP_TOOL_PREFIX".to_owned(),
            "true".to_owned(),
        ),
    ]);
    let config = ConfigLoader { lookup }.load("").unwrap();
    let state = state_over(&config, None);
    let mut ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    ports.snapshot(&McpState::shared(&state)).await;
    assert_eq!(ports.settings.tags.separator, "__");
    assert!(ports.settings.tags.short_prefix_enabled);
    assert!(!ports.settings.tags.disable_user_agent_tags);
    assert!(ports.settings.tags.extra_spend_tag_headers.is_empty());
}

#[tokio::test]
async fn execution_log() {
    let state = state_over(&empty_config(), None);
    let ports = McpLlmTools::<UserAPIKeyAuth>::from_state(&state);
    let before = chrono::Utc::now();
    let stamp = ports.now();
    assert!((before..=chrono::Utc::now()).contains(&stamp));
    let first = Uuid::parse_str(&ports.new_call_id()).unwrap();
    assert_ne!(first, Uuid::parse_str(&ports.new_call_id()).unwrap());
    let _area = McpState::shared(&state);
    assert!(ports.initialize(&LogRequest::default()).await.is_err());
    let mut data = json!({
            "model":"MCP: alpha-echo", "call_type":"call_mcp_tool",
            "litellm_trace_id":"chat-trace",
            "input":[{"role":"tool","content":"go"}],
            "metadata":{"tool_name":"echo","tags":["request"]}
    });
    data["litellm_call_id"] = JsonValue::from(first.to_string());
    let request = LogRequest {
        start: Some(stamp),
        route: "/responses/mcp/call_tool",
        data: serde_json::from_value(data).unwrap(),
    };
    let active = ports.initialize(&request).await.unwrap().unwrap();
    active.pre_call(&request).await.unwrap();
    let details = serde_json::to_value(active.model_call_details()).unwrap();
    assert_eq!(details["litellm_trace_id"], "chat-trace");
    assert_eq!(details["metadata"]["tool_name"], "echo");
    assert_eq!(details["metadata"]["tags"], json!(["request"]));
    assert!(details["api_call_start_time"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_without_tools() {
    let (status, body, actions) = manual("litellm_proxy", false, Some("absent")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(actions, ["list", "model"]);
    assert!(!body.contains("mcp_list_tools"), "{body}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responses_dispatch_failure() {
    let record = Arc::new(Record {
        actions: Mutex::default(),
        requests: Mutex::default(),
        scenario: Scenario::SlowTool,
    });
    let body = exchange("/openai/v1/responses", false, &record).await;
    assert!(body.contains("finished"), "{body}");
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "model", "list"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_gateway_selection() {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let mut data = json!({
        "model":"other-model","messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"external","server_url":"https://external.example/mcp/foreign"}]
    });
    let path = "/v1/chat/completions";
    let (status, body) = post_gateway(app.clone(), path, &data).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("anthropic answer"), "{body}");
    data["model"] = json!("mcp-model");
    data["tools"][0] = json!({"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","allowed_tools":42,"headers":{"x-secret":"never-send"}});
    let (rejected, reason) = post_gateway(app, path, &data).await;
    assert_eq!(rejected, StatusCode::BAD_REQUEST, "{reason}");
    assert!(reason.contains("tools[0].allowed_tools"), "{reason}");
    assert!(!reason.contains("never-send"));
    assert!(record.actions.lock().unwrap().is_empty());
    shutdown(&state, &mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_followup_rate_limit() {
    let record = Arc::new(Record {
        actions: Mutex::default(),
        requests: Mutex::default(),
        scenario: Scenario::RateLimit,
    });
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let data = json!({
        "model":"mcp-model","messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]
    });
    let (status, body) = post_gateway(app, "/v1/chat/completions", &data).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(record.requests.lock().unwrap().len(), 2);
    let error: JsonValue = serde_json::from_str(&body).unwrap();
    assert_eq!(error["error"]["code"], "429");
    shutdown(&state, &mut tasks).await;
}

#[tokio::test(start_paused = true)]
async fn chat_followup_deadline() {
    use betterlite_core::{api::chat_mcp_loop::error::ChatMcpError, operation::chat::ChatFailure};
    use betterlite_openai::chat::execution::ChatError;
    let elapsed = timeout(Duration::from_secs(1), pending::<()>())
        .await
        .unwrap_err();
    assert!(matches!(
        super::chat::loop_failure(ChatMcpError::Timeout(elapsed)),
        ChatFailure::Route(ChatError::Timeout)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_rejects_bad_controls() {
    let record = Arc::default();
    let mut tasks = JoinSet::new();
    let (app, state) = boot(&record, &mut tasks).await;
    let data = json!({
        "model":"mcp-model", "stream_chunk_size":0, "messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy"}]
    });
    let (status, body) = post_gateway(app, "/v1/chat/completions", &data).await;
    assert!(status.is_client_error(), "{status} {body}");
    assert!(record.actions.lock().unwrap().is_empty());
    shutdown(&state, &mut tasks).await;
}
