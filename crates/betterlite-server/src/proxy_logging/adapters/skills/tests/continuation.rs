#![allow(
    clippy::too_many_lines,
    reason = "each continuation scenario drives the full hook loop through scripted servers and checks every recorded request"
)]

use std::collections::BTreeMap;
use std::io::ErrorKind::{Interrupted, WouldBlock};
use std::io::{self, ErrorKind, Read, Write as _};
use std::mem::take;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::skills::continuation::messages::{
    ContinuationRequest, MessagesContinuation as _,
};
use betterlite_core::api::skills::hook::response::HookResponse;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchContinuation;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::{Request, read_request};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::super::advisor::build_ports;
use super::super::messages::MessagesDispatchAdapter;
use super::support;
use crate::routes::tests::state_for;

const SERVING_TIMEOUT: Duration = Duration::from_secs(10);
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(2);

const GREETING_HISTORY: &str = r#"[{"role":"user","content":"hello"}]"#;

const TOOL_HISTORY: &str = r#"[{"role":"user","content":"hello"},{"role":"assistant","content":[{"type":"tool_use","id":"toolu_prior","name":"litellm_skill_demo","input":{"query":"ready"}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_prior","content":"skill ready"}]}]"#;

const SKILL_TOOL: &str = r#"{"name":"litellm_skill_demo","description":"Use the skill.","input_schema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}"#;
const ADVISOR_TOOL: &str =
    r#"{"type":"advisor_20260301","name":"advisor","model":"advisor-deployment","max_uses":2}"#;
const ADVISOR_GROUP_TOOL: &str =
    r#"{"type":"advisor_20260301","name":"advisor","model":"advisor-test","max_uses":2}"#;
const WILDCARD_ADVISOR_TOOL: &str =
    r#"{"type":"advisor_20260301","name":"advisor","model":"advisor-special","max_uses":2}"#;
const PROVIDER_MODEL: &str = "anthropic/claude-3-haiku-20240307";
const CATALOG_MODEL: &str = "claude-3-haiku-20240307";
const ADVISOR_FAILURE: &str =
    r#"{"type":"error","error":{"type":"api_error","message":"advisor unavailable"}}"#;

const TOOL_USE_REPLY: &str = r#"{"id":"msg_tool","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"checking"},{"type":"tool_use","id":"toolu_1","name":"litellm_skill_demo","input":{"query":"x"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;

const EXECUTOR_FIRST: &str = r#"{"id":"msg_exec_1","type":"message","role":"assistant","model":"MiniMax-M2","content":[{"type":"text","text":"working"},{"type":"tool_use","id":"toolu_adv","name":"advisor","input":{"question":"what now?"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;

const ADVISOR_REPLY: &str = r#"{"id":"msg_adv_1","type":"message","role":"assistant","model":"MiniMax-M2","content":[{"type":"text","text":"guidance"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}"#;

const EXECUTOR_FINAL: &str = r#"{"id":"msg_exec_2","type":"message","role":"assistant","model":"MiniMax-M2","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":2}}"#;

struct ScriptedServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    workers: JoinSet<()>,
}

impl Drop for ScriptedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl ScriptedServer {
    fn start(responses: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let mut workers = JoinSet::new();
        workers.spawn_blocking(move || {
            serve_script(&listener, responses, &recorded, &worker_stop);
        });
        Self {
            address,
            requests,
            stop,
            workers,
        }
    }

    async fn finish(mut self) -> Vec<Request> {
        self.stop.store(true, Ordering::SeqCst);
        while let Some(joined) = timeout(SERVING_TIMEOUT, self.workers.join_next())
            .await
            .unwrap()
        {
            joined.unwrap();
        }
        let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        take(&mut requests)
    }
}

fn serve_script(
    listener: &TcpListener,
    responses: Vec<Vec<u8>>,
    requests: &Mutex<Vec<Request>>,
    stop: &AtomicBool,
) {
    for response in responses {
        let accept_deadline = Instant::now().checked_add(SOCKET_TIMEOUT).unwrap();
        let Some(mut stream) = accept_scripted(listener, stop, accept_deadline) else {
            return;
        };
        stream.set_nonblocking(true).unwrap();
        let io_deadline = Instant::now().checked_add(SOCKET_TIMEOUT).unwrap();
        let mut reader = BoundedStream {
            stream: &mut stream,
            stop,
            deadline: io_deadline,
        };
        let Ok(request) = read_request(&mut reader) else {
            return;
        };
        requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        if !write_response(&mut stream, &response, stop, io_deadline) {
            return;
        }
    }
}

fn accept_scripted(
    listener: &TcpListener,
    stop: &AtomicBool,
    deadline: Instant,
) -> Option<TcpStream> {
    loop {
        if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return None;
        }
        match listener.accept() {
            Ok((stream, _peer)) => return Some(stream),
            Err(error) if error.kind() == WouldBlock => thread::park_timeout(POLL_INTERVAL),
            Err(error) if error.kind() == Interrupted => {}
            Err(_) => return None,
        }
    }
}

struct BoundedStream<'socket> {
    stream: &'socket mut TcpStream,
    stop: &'socket AtomicBool,
    deadline: Instant,
}

impl Read for BoundedStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.stop.load(Ordering::SeqCst) || Instant::now() >= self.deadline {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    "the scripted server stopped before the request arrived",
                ));
            }
            match self.stream.read(buf) {
                Ok(count) => return Ok(count),
                Err(error) if error.kind() == WouldBlock => thread::park_timeout(POLL_INTERVAL),
                Err(error) if error.kind() == Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

fn write_response(
    stream: &mut TcpStream,
    response: &[u8],
    stop: &AtomicBool,
    deadline: Instant,
) -> bool {
    let mut written = 0_usize;
    while written < response.len() {
        if stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return false;
        }
        match stream.write(&response[written..]) {
            Ok(0) => return false,
            Ok(count) => written = written.saturating_add(count),
            Err(error) if error.kind() == WouldBlock => thread::park_timeout(POLL_INTERVAL),
            Err(error) if error.kind() == Interrupted => {}
            Err(_) => return false,
        }
    }
    let _shutdown = stream.shutdown(Shutdown::Write);
    true
}

fn continuation_request(
    model: &str,
    tools: &str,
    max_tokens: u64,
    messages: &str,
) -> ContinuationRequest {
    ContinuationRequest {
        model: model.to_owned(),
        messages: serde_json::from_str(messages).unwrap(),
        tools: serde_json::from_str(tools).unwrap(),
        max_tokens,
    }
}

fn rendered_response(response: Option<HookResponse>) -> JsonValue {
    let Some(HookResponse::Dict(fields)) = response else {
        panic!("the continuation did not answer a response object");
    };
    JsonValue::Object(fields)
}

fn body_json(request: &Request) -> JsonValue {
    serde_json::from_str(&request.body).unwrap()
}

fn text_at<'body>(body: &'body JsonValue, pointer: &str) -> Option<&'body str> {
    body.pointer(pointer).and_then(JsonValue::as_str)
}

fn provider_environment_at(api_base: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            String::from("ANTHROPIC_API_KEY"),
            String::from("sk-environment"),
        ),
        (String::from("ANTHROPIC_API_BASE"), api_base.to_owned()),
    ])
}

fn advisor_config(executor_base: &str, advisor_base: &str) -> Config {
    support::load_with_environment(
        &format!(
            "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: {advisor_base}\n      api_key: sk-advisor\n    model_info:\n      id: advisor-deployment\n"
        ),
        provider_environment_at(executor_base),
    )
}

fn wildcard_advisor_config(executor_base: &str, advisor_base: &str) -> Config {
    support::load_with_environment(
        &format!(
            "model_list:\n  - model_name: advisor-*\n    litellm_params:\n      model: minimax/MiniMax-M2-*\n      api_base: {advisor_base}\n      api_key: sk-wildcard\n    model_info:\n      id: wildcard-deployment\n"
        ),
        provider_environment_at(executor_base),
    )
}

fn advisor_fallback_config(executor_base: &str, first_base: &str, fallback_base: &str) -> Config {
    support::load_with_environment(
        &format!(
            "model_list:\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: {first_base}\n      api_key: sk-advisor\n    model_info:\n      id: advisor-deployment\n  - model_name: advisor-fallback\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: {fallback_base}\n      api_key: sk-fallback\n    model_info:\n      id: fallback-deployment\nrouter_settings:\n  num_retries: 0\n  fallbacks:\n    - advisor-test: [advisor-fallback]\n"
        ),
        provider_environment_at(executor_base),
    )
}

fn start_advisor_servers() -> (ScriptedServer, ScriptedServer) {
    let executor = ScriptedServer::start(vec![
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            EXECUTOR_FIRST,
        ),
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            EXECUTOR_FINAL,
        ),
    ]);
    let advisor = ScriptedServer::start(vec![reply(
        "200 OK",
        &[("content-type", "application/json")],
        ADVISOR_REPLY,
    )]);
    (executor, advisor)
}

const ANTHROPIC_FIELDS: &[(&str, &str)] = &[
    ("/tools/0/name", "litellm_skill_demo"),
    ("/messages/0/role", "user"),
    ("/messages/0/content", "hello"),
    ("/messages/1/role", "assistant"),
    ("/messages/1/content/0/type", "tool_use"),
    ("/messages/1/content/0/id", "toolu_prior"),
    ("/messages/1/content/0/name", "litellm_skill_demo"),
    ("/messages/1/content/0/input/query", "ready"),
    ("/messages/2/role", "user"),
    ("/messages/2/content/0/type", "tool_result"),
    ("/messages/2/content/0/tool_use_id", "toolu_prior"),
    ("/messages/2/content/0/content", "skill ready"),
];

const ADVISOR_FIELDS: &[(&str, &str)] = &[
    ("/messages/0/content", "hello"),
    ("/messages/1/role", "assistant"),
    ("/messages/1/content/0/type", "text"),
    ("/messages/1/content/0/text", "working"),
    ("/messages/2/role", "user"),
    ("/messages/2/content", "what now?"),
];

fn assert_fields(body: &JsonValue, fields: &[(&str, &str)]) {
    for (pointer, expected) in fields {
        assert_eq!(text_at(body, pointer), Some(*expected));
    }
}

fn assert_request_head(request: &Request, api_key: &str) {
    assert!(request.line.starts_with("POST /v1/messages "));
    let head = request.head.to_ascii_lowercase();
    let key_header = format!("x-api-key: {api_key}");
    assert!(head.contains(&key_header));
}

fn assert_request_limits(body: &JsonValue, max_tokens: u64, model_fragment: &str) {
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(max_tokens)
    );
    assert!(text_at(body, "/model").is_some_and(|model| model.contains(model_fragment)));
}

fn assert_request_envelope(
    request: &Request,
    api_key: &str,
    max_tokens: u64,
    model_fragment: &str,
) -> JsonValue {
    assert_request_head(request, api_key);
    let body = body_json(request);
    assert_request_limits(&body, max_tokens, model_fragment);
    body
}

fn assert_skill_tool(body: &JsonValue) {
    let expected: JsonValue = serde_json::from_str(SKILL_TOOL).unwrap();
    assert_eq!(body.pointer("/tools/0"), Some(&expected));
}

fn assert_anthropic_request(request: &Request) {
    let body = assert_request_envelope(request, "sk-environment", 64_u64, CATALOG_MODEL);
    assert_fields(&body, ANTHROPIC_FIELDS);
    assert_skill_tool(&body);
}

fn assert_executor_first(request: &Request) {
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-environment")
    );
    assert!(!request.body.contains("advisor_20260301"));
    let body = body_json(request);
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(32_u64)
    );
    assert!(text_at(&body, "/model").is_some_and(|model| model.contains(CATALOG_MODEL)));
    assert_eq!(text_at(&body, "/tools/0/name"), Some("litellm_skill_demo"));
    assert_eq!(text_at(&body, "/tools/1/name"), Some("advisor"));
    assert!(
        text_at(&body, "/tools/1/description")
            .unwrap()
            .starts_with("Consult a highly intelligent advisor model")
    );
    assert_eq!(
        text_at(&body, "/tools/1/input_schema/required/0"),
        Some("question")
    );
}

fn assert_advisor_body(body: &JsonValue) {
    assert!(body.get("tools").is_none());
    let messages = body.get("messages").and_then(JsonValue::as_array).unwrap();
    assert_eq!(messages.len(), 3_usize);
}

fn assert_advisor_request(request: &Request) {
    assert_advisor_request_with(request, "sk-advisor", "MiniMax-M2");
}

fn assert_advisor_request_with(request: &Request, api_key: &str, model_fragment: &str) {
    assert!(!request.body.contains("litellm_skill_demo"));
    assert!(!request.body.contains("advisor_20260301"));
    let body = assert_request_envelope(request, api_key, 32_u64, model_fragment);
    assert_advisor_body(&body);
    assert_fields(&body, ADVISOR_FIELDS);
}

fn assert_executor_second(request: &Request) {
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-environment")
    );
    assert!(!request.body.contains("advisor_20260301"));
    let body = body_json(request);
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(32_u64)
    );
    assert!(text_at(&body, "/model").is_some_and(|model| model.contains(CATALOG_MODEL)));
    assert_executor_second_tools(&body);
    assert_executor_second_messages(&body);
}

fn assert_executor_second_tools(body: &JsonValue) {
    assert_eq!(text_at(body, "/tools/0/name"), Some("litellm_skill_demo"));
    assert_eq!(text_at(body, "/tools/1/name"), Some("advisor"));
}

fn assert_executor_second_messages(body: &JsonValue) {
    let messages = body.get("messages").and_then(JsonValue::as_array).unwrap();
    assert_eq!(messages.len(), 3_usize);
    assert_eq!(text_at(body, "/messages/0/content"), Some("hello"));
    assert_eq!(text_at(body, "/messages/1/role"), Some("assistant"));
    assert_eq!(text_at(body, "/messages/1/content/0/text"), Some("working"));
    assert_eq!(
        text_at(body, "/messages/1/content/1/type"),
        Some("tool_use")
    );
    assert_eq!(text_at(body, "/messages/1/content/1/id"), Some("toolu_adv"));
    assert_eq!(text_at(body, "/messages/1/content/1/name"), Some("advisor"));
    assert_eq!(
        text_at(body, "/messages/1/content/1/input/question"),
        Some("what now?")
    );
    assert_eq!(text_at(body, "/messages/2/role"), Some("user"));
    assert_eq!(
        text_at(body, "/messages/2/content/0/type"),
        Some("tool_result")
    );
    assert_eq!(
        text_at(body, "/messages/2/content/0/tool_use_id"),
        Some("toolu_adv")
    );
    assert_eq!(
        text_at(body, "/messages/2/content/0/content"),
        Some("guidance")
    );
}

#[tokio::test]
async fn skills_continuation_tool_use_routes_through_server_state() {
    let environment_server = ScriptedServer::start(vec![reply(
        "200 OK",
        &[("content-type", "application/json")],
        TOOL_USE_REPLY,
    )]);
    let deployment_server = message_server();
    let environment = provider_environment_at(&format!("http://{}", environment_server.address));
    let deployment_base = format!("http://{}", deployment_server.address);
    let model_list = format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {deployment_base}\n      api_key: sk-model-list\n    model_info:\n      id: executor-deployment\n"
    );
    let state = state_for(&support::load_with_environment(&model_list, environment));
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter {
            ports: build_ports(&state),
        },
    };
    let request = continuation_request(
        PROVIDER_MODEL,
        &format!("[{SKILL_TOOL}]"),
        64_u64,
        TOOL_HISTORY,
    );
    let response = timeout(SERVING_TIMEOUT, continuation.create(&request))
        .await
        .unwrap()
        .unwrap();
    let rendered = rendered_response(response);
    assert_eq!(text_at(&rendered, "/id"), Some("msg_tool"));
    assert_eq!(text_at(&rendered, "/stop_reason"), Some("tool_use"));
    assert_eq!(text_at(&rendered, "/content/1/type"), Some("tool_use"));
    assert_eq!(text_at(&rendered, "/content/1/id"), Some("toolu_1"));
    assert_eq!(
        text_at(&rendered, "/content/1/name"),
        Some("litellm_skill_demo")
    );
    assert_eq!(text_at(&rendered, "/content/1/input/query"), Some("x"));
    let environment_requests = environment_server.finish().await;
    let deployment_requests = deployment_server.finish().await;
    assert_eq!(environment_requests.len(), 1_usize);
    assert!(deployment_requests.is_empty());
    assert_anthropic_request(&environment_requests[0]);
}

#[tokio::test]
async fn skills_continuation_runs_advisor_loop_with_skill_tool() {
    let (executor, advisor) = start_advisor_servers();
    let config = advisor_config(
        &format!("http://{}", executor.address),
        &format!("http://{}", advisor.address),
    );
    let state = state_for(&config);
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter {
            ports: build_ports(&state),
        },
    };
    let request = continuation_request(
        PROVIDER_MODEL,
        &format!("[{SKILL_TOOL},{ADVISOR_TOOL}]"),
        32_u64,
        GREETING_HISTORY,
    );
    let response = timeout(SERVING_TIMEOUT, continuation.create(&request))
        .await
        .unwrap()
        .unwrap();
    let rendered = rendered_response(response);
    assert_eq!(text_at(&rendered, "/id"), Some("msg_exec_2"));
    assert_eq!(text_at(&rendered, "/content/0/text"), Some("hello"));
    assert_eq!(text_at(&rendered, "/stop_reason"), Some("end_turn"));
    let executor_requests = executor.finish().await;
    let advisor_requests = advisor.finish().await;
    assert_eq!(executor_requests.len(), 2_usize);
    assert_eq!(advisor_requests.len(), 1_usize);
    assert_executor_first(&executor_requests[0]);
    assert_advisor_request(&advisor_requests[0]);
    assert_executor_second(&executor_requests[1]);
}

#[tokio::test]
async fn skills_continuation_routes_advisor_wildcard_to_pattern_deployment() {
    let (executor, advisor) = start_advisor_servers();
    let config = wildcard_advisor_config(
        &format!("http://{}", executor.address),
        &format!("http://{}", advisor.address),
    );
    let state = state_for(&config);
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter {
            ports: build_ports(&state),
        },
    };
    let request = continuation_request(
        PROVIDER_MODEL,
        &format!("[{SKILL_TOOL},{WILDCARD_ADVISOR_TOOL}]"),
        32_u64,
        GREETING_HISTORY,
    );
    let response = timeout(SERVING_TIMEOUT, continuation.create(&request))
        .await
        .unwrap()
        .unwrap();
    let rendered = rendered_response(response);
    assert_eq!(text_at(&rendered, "/id"), Some("msg_exec_2"));
    assert_eq!(text_at(&rendered, "/content/0/text"), Some("hello"));
    assert_eq!(text_at(&rendered, "/stop_reason"), Some("end_turn"));
    let executor_requests = executor.finish().await;
    let advisor_requests = advisor.finish().await;
    assert_eq!(executor_requests.len(), 2_usize);
    assert_eq!(advisor_requests.len(), 1_usize);
    assert_executor_first(&executor_requests[0]);
    assert_advisor_request_with(&advisor_requests[0], "sk-wildcard", "MiniMax-M2-special");
    assert_executor_second(&executor_requests[1]);
}

#[tokio::test]
async fn skills_continuation_falls_back_to_configured_advisor_endpoint() {
    let executor = ScriptedServer::start(vec![
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            EXECUTOR_FIRST,
        ),
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            EXECUTOR_FINAL,
        ),
    ]);
    let failed = ScriptedServer::start(vec![reply(
        "500 Internal Server Error",
        &[("content-type", "application/json")],
        ADVISOR_FAILURE,
    )]);
    let fallback = ScriptedServer::start(vec![reply(
        "200 OK",
        &[("content-type", "application/json")],
        ADVISOR_REPLY,
    )]);
    let config = advisor_fallback_config(
        &format!("http://{}", executor.address),
        &format!("http://{}", failed.address),
        &format!("http://{}", fallback.address),
    );
    let state = state_for(&config);
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter {
            ports: build_ports(&state),
        },
    };
    let request = continuation_request(
        PROVIDER_MODEL,
        &format!("[{SKILL_TOOL},{ADVISOR_GROUP_TOOL}]"),
        32_u64,
        GREETING_HISTORY,
    );
    let response = timeout(SERVING_TIMEOUT, continuation.create(&request))
        .await
        .unwrap()
        .unwrap();
    let rendered = rendered_response(response);
    assert_eq!(text_at(&rendered, "/id"), Some("msg_exec_2"));
    assert_eq!(text_at(&rendered, "/content/0/text"), Some("hello"));
    let executor_requests = executor.finish().await;
    let failed_requests = failed.finish().await;
    let fallback_requests = fallback.finish().await;
    assert_eq!(executor_requests.len(), 2_usize);
    assert_eq!(failed_requests.len(), 1_usize);
    assert_eq!(fallback_requests.len(), 1_usize);
    assert_executor_first(&executor_requests[0]);
    assert_advisor_request_with(&failed_requests[0], "sk-advisor", "MiniMax-M2");
    assert_advisor_request_with(&fallback_requests[0], "sk-fallback", "MiniMax-M2");
    assert_executor_second(&executor_requests[1]);
}

fn message_server() -> ScriptedServer {
    ScriptedServer::start(vec![reply(
        "200 OK",
        &[("content-type", "application/json")],
        support::MESSAGE,
    )])
}

async fn assert_environment_continuation(
    config: Config,
    model: &str,
    environment_server: ScriptedServer,
    deployment_server: ScriptedServer,
) {
    let state = state_for(&config);
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter {
            ports: build_ports(&state),
        },
    };
    let request = continuation_request(model, &format!("[{SKILL_TOOL}]"), 64_u64, GREETING_HISTORY);
    let response = timeout(SERVING_TIMEOUT, continuation.create(&request))
        .await
        .unwrap()
        .unwrap();
    let rendered = rendered_response(response);
    assert_eq!(text_at(&rendered, "/id"), Some("msg_1"));
    assert_eq!(text_at(&rendered, "/content/0/text"), Some("hello"));
    let environment_requests = environment_server.finish().await;
    let deployment_requests = deployment_server.finish().await;
    assert_eq!(environment_requests.len(), 1_usize);
    assert!(deployment_requests.is_empty());
    let body = assert_request_envelope(
        &environment_requests[0],
        "sk-environment",
        64_u64,
        CATALOG_MODEL,
    );
    assert_skill_tool(&body);
}

#[tokio::test]
async fn skills_continuation_uses_environment_credentials_for_provider_model() {
    let environment_server = message_server();
    let deployment_server = message_server();
    let environment = provider_environment_at(&format!("http://{}", environment_server.address));
    let deployment_base = format!("http://{}", deployment_server.address);
    let model_list = format!(
        "model_list:\n  - model_name: anthropic/claude-3-haiku-20240307\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {deployment_base}\n      api_key: sk-model-list\n    model_info:\n      id: model-name-decoy\n  - model_name: decoy-deployment\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {deployment_base}\n      api_key: sk-model-list\n    model_info:\n      id: anthropic/claude-3-haiku-20240307\n"
    );
    let config = support::load_with_environment(&model_list, environment);
    assert_environment_continuation(
        config,
        PROVIDER_MODEL,
        environment_server,
        deployment_server,
    )
    .await;
}

#[tokio::test]
async fn skills_continuation_uses_environment_credentials_for_deployment_id_model() {
    let environment_server = message_server();
    let deployment_server = message_server();
    let environment = provider_environment_at(&format!("http://{}", environment_server.address));
    let deployment_base = format!("http://{}", deployment_server.address);
    let model_list = format!(
        "model_list:\n  - model_name: decoy-deployment\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {deployment_base}\n      api_key: sk-model-list\n    model_info:\n      id: anthropic/claude-3-haiku-20240307\n"
    );
    let config = support::load_with_environment(&model_list, environment);
    assert_environment_continuation(
        config,
        PROVIDER_MODEL,
        environment_server,
        deployment_server,
    )
    .await;
}

#[tokio::test]
async fn skills_continuation_uses_environment_credentials_for_bare_catalog_model() {
    let environment_server = message_server();
    let deployment_server = message_server();
    let environment = provider_environment_at(&format!("http://{}", environment_server.address));
    let deployment_base = format!("http://{}", deployment_server.address);
    let model_list = format!(
        "model_list:\n  - model_name: \"claude-*\"\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {deployment_base}\n      api_key: sk-model-list\n    model_info:\n      id: wildcard-decoy\n"
    );
    let config = support::load_with_environment(&model_list, environment);
    assert_environment_continuation(config, CATALOG_MODEL, environment_server, deployment_server)
        .await;
}
