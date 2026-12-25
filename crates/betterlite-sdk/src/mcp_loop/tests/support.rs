#![cfg_attr(
    test,
    expect(
        clippy::default_numeric_fallback,
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "the fake MCP server's wire payloads are serde_json values built with json!"
    )
)]

use std::collections::{BTreeMap, VecDeque};
use std::future::pending;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request as IncomingRequest, State};
use axum::response::Response;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use http::StatusCode;
use http::header::{CONTENT_TYPE, HeaderValue};
use indexmap::IndexMap;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::completion_request::args::JsonObject;
use crate::completion_request::call::{PreparedCall, PreparedOptionalParams};
use crate::mcp_loop::convert::McpServerSettings;
use crate::mcp_loop::runner::ChatMcpRunner;
use crate::mcp_loop::service::McpTransports;

pub(crate) fn fixed_clock() -> i64 {
    // A fixed clock keeps the loop's tool log timestamps stable across runs.
    1_700_000_000
}

pub(crate) fn transports() -> McpTransports {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
        .expect("the empty environment resolves no proxy");
    McpTransports {
        proxy: Arc::new(proxy),
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: "betterlite-test".to_owned(),
        },
    }
}

pub(crate) fn settings(url: &str, auth_value: Option<&str>) -> McpServerSettings {
    let encoded = json!({
        "url": url,
        "transport": "http",
        "auth_type": "bearer_token",
        "auth_value": auth_value,
    });
    serde_json::from_value(encoded).expect("the server settings parse")
}

pub(crate) fn runner(settings: McpServerSettings, runtime: &Handle) -> ChatMcpRunner {
    let servers = BTreeMap::from([("fake".to_owned(), settings)]);
    ChatMcpRunner::new(
        servers,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        runtime.clone(),
    )
    .expect("the runner builds")
}

pub(crate) fn test_runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("the test runtime builds")
}

pub(crate) fn tool(server: &str, approval: Option<&str>) -> Json {
    let url = format!("litellm_proxy/mcp/{server}");
    let mut fields = IndexMap::from([
        ("type".to_owned(), Json::Text("mcp".to_owned())),
        ("server_url".to_owned(), Json::Text(url)),
    ]);
    if let Some(value) = approval {
        fields.insert("require_approval".to_owned(), Json::Text(value.to_owned()));
    }
    Json::Object(fields)
}

pub(crate) fn completion(content: &str) -> Json {
    let message: Json = serde_json::from_value(json!({"role": "assistant", "content": content}))
        .expect("the message parses");
    reply(&message, "stop")
}

pub(crate) fn tool_call(name: &str) -> Json {
    let arguments = json!({"q": "x"}).to_string();
    let message: Json = serde_json::from_value(json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": "call-1",
            "type": "function",
            "function": {"name": name, "arguments": arguments},
        }],
    }))
    .expect("the message parses");
    reply(&message, "tool_calls")
}

fn reply(message: &Json, finish_reason: &str) -> Json {
    let encoded = json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 1_700_000_000,
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason,
        }],
    });
    serde_json::from_value(encoded).expect("the completion parses")
}

pub(crate) fn prepared(tools: Option<Vec<Json>>, stream: bool, kwargs: JsonObject) -> PreparedCall {
    let messages = serde_json::from_value(json!([{"role": "user", "content": "hi"}]))
        .expect("the message parses");
    PreparedCall {
        model: "gpt-4o".to_owned(),
        custom_llm_provider: None,
        messages,
        tools,
        kwargs,
        options: PreparedOptionalParams::default(),
        non_default_params: JsonObject::default(),
        litellm_params: CallParams::default(),
        headers: AdditionalHeaders::default(),
        api_key: None,
        api_base: None,
        timeout: None,
        max_retries: None,
        stream,
        choice_count: None,
        model_info: JsonObject::default(),
        hidden_params: JsonObject::default(),
        custom_prompt_dict: JsonObject::default(),
        base_model: None,
    }
}

pub(crate) fn kwargs(entries: Vec<(&str, Json)>) -> JsonObject {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

pub(crate) fn stream_reply(chunks: Vec<Json>) -> CallOutcome {
    CallOutcome::ChatStream(ChatStream {
        model_response: Json::List(chunks),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: AdditionalHeaders::new(),
    })
}

pub(crate) fn stream_chunk(delta: &Json, finish: Option<&str>) -> Json {
    let encoded = json!({
        "id": "stream",
        "created": 1,
        "model": "gpt-4o",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    serde_json::from_value(encoded).expect("the chunk parses")
}

pub(crate) fn stream_tool_calls(name: &str) -> Json {
    let arguments = json!({"q": "s"}).to_string();
    let function = json!({"name": name, "arguments": arguments});
    let call = json!({"index": 0, "id": "call-stream", "type": "function", "function": function});
    let encoded = json!({"role": "assistant", "tool_calls": [call]});
    serde_json::from_value(encoded).expect("the tool-call delta parses")
}

pub(crate) fn stream_content(content: &str) -> Json {
    let encoded = json!({"content": content});
    serde_json::from_value(encoded).expect("the content delta parses")
}

pub(crate) fn empty_delta() -> Json {
    serde_json::from_value(json!({})).expect("the empty delta parses")
}

enum ScriptReply {
    Ready(Result<CallOutcome, CallError>),
    Pending {
        started: CancellationToken,
        dropped: CancellationToken,
    },
}

pub(crate) struct ScriptedTarget {
    replies: Mutex<VecDeque<ScriptReply>>,
    calls: Mutex<Vec<RequestMap>>,
}

impl ScriptedTarget {
    pub(crate) fn new(replies: Vec<Result<CallOutcome, CallError>>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().map(ScriptReply::Ready).collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn queue_pending(&self, started: CancellationToken, dropped: CancellationToken) {
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(ScriptReply::Pending { started, dropped });
    }

    pub(crate) fn calls(&self) -> Vec<RequestMap> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CallTarget for ScriptedTarget {
    fn name(&self) -> &'static str {
        "scripted"
    }

    async fn call(
        &self,
        request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .expect("the script has a reply for every call");
        match reply {
            ScriptReply::Ready(outcome) => outcome,
            ScriptReply::Pending { started, dropped } => {
                let _dropped = dropped.drop_guard();
                started.cancel();
                pending().await
            }
        }
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    pub(crate) http_method: String,
    pub(crate) method: Option<String>,
    pub(crate) authorization: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) tool: Option<String>,
    pub(crate) arguments: Json,
}

// axum serves the same framing the real MCP server does; the handler scripts the JSON-RPC answers.
const BODY_LIMIT: usize = 0x0010_0000;

#[derive(Clone)]
enum ServerMode {
    Normal,
    Refusing,
    Delayed,
}

#[derive(Clone)]
struct ServerState {
    requests: Arc<Mutex<Vec<Recorded>>>,
    mode: ServerMode,
    cleanup_release: Option<Arc<Notify>>,
    tool_call_started: Arc<Notify>,
    completed_deletes: Arc<AtomicUsize>,
}

pub(crate) struct RawMcpServer {
    pub(crate) address: SocketAddr,
    pub(crate) requests: Arc<Mutex<Vec<Recorded>>>,
    pub(crate) tool_call_started: Arc<Notify>,
    pub(crate) completed_deletes: Arc<AtomicUsize>,
    pub(crate) _acceptor: JoinSet<()>,
}

impl RawMcpServer {
    pub(crate) async fn start() -> Self {
        Self::start_with_options(ServerMode::Normal, None).await
    }

    pub(crate) async fn refusing() -> Self {
        Self::start_with_options(ServerMode::Refusing, None).await
    }

    pub(crate) async fn delayed_cleanup(cleanup_release: Option<Arc<Notify>>) -> Self {
        Self::start_with_options(ServerMode::Delayed, cleanup_release).await
    }

    pub(crate) async fn tool_call_started(&self) {
        self.tool_call_started.notified().await;
    }

    async fn start_with_options(mode: ServerMode, cleanup_release: Option<Arc<Notify>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the test server binds");
        let address = listener
            .local_addr()
            .expect("the test server has an address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let tool_call_started = Arc::new(Notify::new());
        let completed_deletes = Arc::new(AtomicUsize::new(0));
        let state = ServerState {
            requests: Arc::clone(&requests),
            mode,
            cleanup_release,
            tool_call_started: Arc::clone(&tool_call_started),
            completed_deletes: Arc::clone(&completed_deletes),
        };
        let app = Router::new().fallback(record).with_state(state);
        let mut acceptor = JoinSet::new();
        acceptor.spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("the test server runs");
        });
        Self {
            address,
            requests,
            tool_call_started,
            completed_deletes,
            _acceptor: acceptor,
        }
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}/mcp", self.address)
    }

    pub(crate) fn requests(&self) -> Vec<Recorded> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn methods(&self) -> Vec<String> {
        self.requests()
            .into_iter()
            .filter_map(|request| request.method)
            .collect()
    }
}

async fn record(State(state): State<ServerState>, request: IncomingRequest) -> Response {
    let (parts, payload) = request.into_parts();
    let body = to_bytes(payload, BODY_LIMIT).await.unwrap_or_default();
    let message: Json = serde_json::from_slice(&body).unwrap_or(Json::Null);
    let headers: BTreeMap<String, String> = parts
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect();
    remember_request(&state, &parts.method, &headers, &message);
    if parts.method == http::Method::DELETE {
        return delete_response(&state).await;
    }
    if text_field(&message, "method") == Some("tools/call") {
        delay_tool_call(&state).await;
    }
    let (status, body_text) = respond(&message, matches!(state.mode, ServerMode::Refusing));
    let mut response = Response::new(Body::from(body_text));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if text_field(&message, "method") == Some("initialize") {
        response
            .headers_mut()
            .insert("mcp-session-id", HeaderValue::from_static("test-session"));
    }
    response
}

fn remember_request(
    state: &ServerState,
    http_method: &http::Method,
    headers: &BTreeMap<String, String>,
    message: &Json,
) {
    let recorded = Recorded {
        http_method: http_method.to_string(),
        method: text_field(message, "method").map(str::to_owned),
        authorization: headers.get("authorization").cloned(),
        headers: headers.clone(),
        tool: field(message, "params")
            .and_then(|params| field(params, "name"))
            .and_then(as_text)
            .map(str::to_owned),
        arguments: field(message, "params")
            .and_then(|params| field(params, "arguments"))
            .cloned()
            .unwrap_or(Json::Null),
    };
    state
        .requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(recorded);
}

async fn delete_response(state: &ServerState) -> Response {
    if let Some(release) = &state.cleanup_release {
        release.notified().await;
    }
    if matches!(state.mode, ServerMode::Delayed) {
        sleep(Duration::from_millis(100)).await;
    }
    state.completed_deletes.fetch_add(1, Ordering::SeqCst);
    Response::builder()
        .status(StatusCode::OK)
        .body(Body::empty())
        .expect("the DELETE response builds")
}

async fn delay_tool_call(state: &ServerState) {
    state.tool_call_started.notify_one();
    if matches!(state.mode, ServerMode::Delayed) {
        sleep(Duration::from_secs(5)).await;
    }
}

fn respond(message: &Json, refusing: bool) -> (u16, String) {
    let Some(method) = text_field(message, "method") else {
        return (202, String::new());
    };
    let Some(id) = field(message, "id") else {
        return (202, String::new());
    };
    let result = match method {
        "initialize" => json!({
            "protocolVersion": version_of(message),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"},
        }),
        "tools/list" => json!({
            "tools": [{
                "name": "search",
                "description": "finds things",
                "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
            }],
        }),
        "tools/call" => serde_json::to_value(call_result(message, refusing))
            .expect("the tool result serializes"),
        _ => {
            let encoded = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "method not found"},
            });
            return (200, encoded.to_string());
        }
    };
    let encoded = json!({"jsonrpc": "2.0", "id": id, "result": result});
    (200, encoded.to_string())
}

fn version_of(message: &Json) -> String {
    field(message, "params")
        .and_then(|params| field(params, "protocolVersion"))
        .and_then(as_text)
        .unwrap_or("2025-06-18")
        .to_owned()
}

fn call_result(message: &Json, refusing: bool) -> Json {
    let called = field(message, "params")
        .and_then(|params| field(params, "name"))
        .and_then(as_text)
        .unwrap_or("");
    let text = if refusing {
        String::from("the tool refused")
    } else {
        format!("called {called}")
    };
    let encoded = json!({
        "content": [{"type": "text", "text": text}],
        "isError": refusing,
    });
    serde_json::from_value(encoded).expect("the tool result parses")
}

fn text_field<'json>(json: &'json Json, name: &str) -> Option<&'json str> {
    field(json, name).and_then(as_text)
}

pub(crate) fn field<'json>(json: &'json Json, name: &str) -> Option<&'json Json> {
    match json {
        Json::Object(entries) => entries.get(name),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

fn as_text(json: &Json) -> Option<&str> {
    match json {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
