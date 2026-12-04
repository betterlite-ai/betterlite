use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::controls::call_params::CallParams;
use betterlite_models::decisions::Json;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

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

pub(crate) fn runner(settings: McpServerSettings) -> ChatMcpRunner {
    let servers = BTreeMap::from([("fake".to_owned(), settings)]);
    ChatMcpRunner::new(servers, &transports(), fixed_clock, ApiLimits::default())
        .expect("the runner builds")
}

pub(crate) fn tool(server: &str, approval: Option<&str>) -> Json {
    let url = format!("litellm_proxy/mcp/{server}");
    let encoded = match approval {
        Some(value) => json!({"type": "mcp", "server_url": url, "require_approval": value}),
        None => json!({"type": "mcp", "server_url": url}),
    };
    serde_json::from_value(encoded).expect("the tool parses")
}

pub(crate) fn completion(content: &str) -> Json {
    let message = json!({"role": "assistant", "content": content});
    reply(&message, "stop")
}

pub(crate) fn tool_call(name: &str) -> Json {
    let arguments = json!({"q": "x"}).to_string();
    let message = json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": "call-1",
            "type": "function",
            "function": {"name": name, "arguments": arguments},
        }],
    });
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

pub(crate) struct ScriptedTarget {
    replies: Mutex<VecDeque<Result<CallOutcome, CallError>>>,
    calls: Mutex<Vec<RequestMap>>,
}

impl ScriptedTarget {
    pub(crate) fn new(replies: Vec<Result<CallOutcome, CallError>>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            calls: Mutex::new(Vec::new()),
        }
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
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .expect("the script has a reply for every call")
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
    pub(crate) method: Option<String>,
    pub(crate) authorization: Option<String>,
    pub(crate) tool: Option<String>,
    pub(crate) arguments: Json,
}

pub(crate) struct RawMcpServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Recorded>>>,
    _acceptor: JoinSet<()>,
}

impl RawMcpServer {
    pub(crate) async fn start() -> Self {
        Self::start_with(false).await
    }

    pub(crate) async fn refusing() -> Self {
        Self::start_with(true).await
    }

    async fn start_with(refusing: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("the test server binds");
        let address = listener
            .local_addr()
            .expect("the test server has an address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut acceptor = JoinSet::new();
        acceptor.spawn(accept(listener, Arc::clone(&requests), refusing));
        Self {
            address,
            requests,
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

async fn accept(listener: TcpListener, requests: Arc<Mutex<Vec<Recorded>>>, refusing: bool) {
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        serve(socket, &requests, refusing).await;
    }
}

async fn serve(mut socket: TcpStream, requests: &Mutex<Vec<Recorded>>, refusing: bool) {
    let Some((body, authorization)) = read_request(&mut socket).await else {
        return;
    };
    let message: Json = serde_json::from_slice(&body).unwrap_or(Json::Null);
    let recorded = Recorded {
        method: text_field(&message, "method").map(str::to_owned),
        authorization,
        tool: field(&message, "params")
            .and_then(|params| field(params, "name"))
            .and_then(as_text)
            .map(str::to_owned),
        arguments: field(&message, "params")
            .and_then(|params| field(params, "arguments"))
            .cloned()
            .unwrap_or(Json::Null),
    };
    requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(recorded);
    let (status, payload) = respond(&message, refusing);
    let head = format!(
        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        payload.len()
    );
    drop(socket.write_all(head.as_bytes()).await);
    drop(socket.write_all(payload.as_bytes()).await);
    drop(socket.shutdown().await);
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

async fn read_request(socket: &mut TcpStream) -> Option<(Vec<u8>, Option<String>)> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 1024];
    let head_end = read_head(socket, &mut bytes, &mut chunk).await?;
    let (length, authorization) = parse_head(&bytes[..head_end])?;
    while bytes.len() < head_end.saturating_add(length) {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    Some((bytes[head_end..].to_vec(), authorization))
}

async fn read_head(socket: &mut TcpStream, bytes: &mut Vec<u8>, chunk: &mut [u8]) -> Option<usize> {
    loop {
        let read = socket.read(chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if let Some(position) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            return Some(position.saturating_add(4));
        }
    }
}

fn parse_head(head: &[u8]) -> Option<(usize, Option<String>)> {
    let text = String::from_utf8(head.to_vec()).ok()?;
    let mut lines = text.split("\r\n");
    drop(lines.next()?);
    let mut length = 0_usize;
    let mut authorization = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            length = value.trim().parse().ok()?;
        }
        if name.trim().eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim().to_owned());
        }
    }
    Some((length, authorization))
}
