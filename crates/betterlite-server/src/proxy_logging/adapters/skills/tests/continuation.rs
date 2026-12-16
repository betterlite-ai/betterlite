use std::mem::take;
use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::skills::continuation::messages::{
    ContinuationRequest, MessagesContinuation as _,
};
use betterlite_core::api::skills::hook::response::HookResponse;
use betterlite_core::api::skills::wiring::messages::MessagesDispatchContinuation;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::super::messages::MessagesDispatchAdapter;
use super::support;
use crate::routes::tests::state_for;

const SERVING_TIMEOUT: Duration = Duration::from_secs(10);

const SKILL_TOOL: &str = r#"{"name":"litellm_skill_demo","description":"Use the skill.","input_schema":{"type":"object","properties":{},"required":[]}}"#;
const ADVISOR_TOOL: &str =
    r#"{"type":"advisor_20260301","name":"advisor","model":"advisor-test","max_uses":2}"#;

const TOOL_USE_REPLY: &str = r#"{"id":"msg_tool","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"checking"},{"type":"tool_use","id":"toolu_1","name":"litellm_skill_demo","input":{"query":"x"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;

const EXECUTOR_FIRST: &str = r#"{"id":"msg_exec_1","type":"message","role":"assistant","model":"MiniMax-M2","content":[{"type":"text","text":"working"},{"type":"tool_use","id":"toolu_adv","name":"advisor","input":{"question":"what now?"}}],"stop_reason":"tool_use","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;

const ADVISOR_REPLY: &str = r#"{"id":"msg_adv_1","type":"message","role":"assistant","model":"MiniMax-M2","content":[{"type":"text","text":"guidance"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":1}}"#;

const EXECUTOR_FINAL: &str = r#"{"id":"msg_exec_2","type":"message","role":"assistant","model":"MiniMax-M2","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":5,"output_tokens":2}}"#;

struct ScriptedServer {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    workers: JoinSet<()>,
}

impl ScriptedServer {
    async fn start(responses: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let mut workers = JoinSet::new();
        workers.spawn(async move {
            serve_script(listener, responses, recorded).await;
        });
        Self {
            address,
            requests,
            workers,
        }
    }

    async fn finish(mut self) -> Vec<Request> {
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

async fn serve_script(
    listener: TcpListener,
    responses: Vec<Vec<u8>>,
    requests: Arc<Mutex<Vec<Request>>>,
) {
    for response in responses {
        let (mut stream, _peer) = listener.accept().await.unwrap();
        let request = read_http(&mut stream).await;
        requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        stream.write_all(&response).await.unwrap();
        stream.shutdown().await.unwrap();
    }
}

fn header_end(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index.saturating_add(4))
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("content-length") {
                return None;
            }
            Some(value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0)
}

fn request_bounds(received: &[u8]) -> Option<(usize, usize)> {
    let head_end = header_end(received)?;
    let head = from_utf8(&received[..head_end]).ok()?;
    let length = content_length(head);
    (received.len() >= head_end.saturating_add(length)).then_some((head_end, length))
}

async fn read_http(stream: &mut TcpStream) -> Request {
    let mut received = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        if let Some((head_end, length)) = request_bounds(&received) {
            return build_request(&received, head_end, length);
        }
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "the upstream closed before sending a request");
        received.extend_from_slice(&chunk[..read]);
    }
}

fn build_request(received: &[u8], head_end: usize, length: usize) -> Request {
    let head = from_utf8(&received[..head_end]).unwrap().to_owned();
    let body_end = head_end.saturating_add(length);
    let body = from_utf8(&received[head_end..body_end]).unwrap().to_owned();
    let line = head.lines().next().unwrap_or_default().to_owned();
    Request { line, head, body }
}

fn continuation_request(model: &str, tools: &str, max_tokens: u64) -> ContinuationRequest {
    ContinuationRequest {
        model: model.to_owned(),
        messages: serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap(),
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

fn advisor_config(executor_base: &str, advisor_base: &str) -> Config {
    support::load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: {executor_base}\n      api_key: sk-upstream\n    model_info:\n      id: executor-deployment\n  - model_name: advisor-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: {advisor_base}\n      api_key: sk-advisor\n    model_info:\n      id: advisor-deployment\n"
    ))
}

async fn start_advisor_servers() -> (ScriptedServer, ScriptedServer) {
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
    ])
    .await;
    let advisor = ScriptedServer::start(vec![reply(
        "200 OK",
        &[("content-type", "application/json")],
        ADVISOR_REPLY,
    )])
    .await;
    (executor, advisor)
}

fn assert_anthropic_request(request: &Request) {
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-upstream")
    );
    let body = body_json(request);
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(64_u64)
    );
    assert!(
        text_at(&body, "/model").is_some_and(|model| model.contains("claude-3-haiku-20240307"))
    );
    assert_eq!(text_at(&body, "/tools/0/name"), Some("litellm_skill_demo"));
}

fn assert_executor_first(request: &Request) {
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-upstream")
    );
    assert!(!request.body.contains("advisor_20260301"));
    let body = body_json(request);
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(32_u64)
    );
    assert!(text_at(&body, "/model").is_some_and(|model| model.contains("MiniMax-M2")));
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

fn assert_advisor_request(request: &Request) {
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-advisor")
    );
    assert!(!request.body.contains("litellm_skill_demo"));
    assert!(!request.body.contains("advisor_20260301"));
    let body = body_json(request);
    assert!(body.get("tools").is_none());
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(32_u64)
    );
    assert!(text_at(&body, "/model").is_some_and(|model| model.contains("MiniMax-M2")));
    let messages = body.get("messages").and_then(JsonValue::as_array).unwrap();
    assert_eq!(messages.len(), 3_usize);
    assert_eq!(text_at(&body, "/messages/0/content"), Some("hello"));
    assert_eq!(text_at(&body, "/messages/1/role"), Some("assistant"));
    assert_eq!(text_at(&body, "/messages/1/content/0/type"), Some("text"));
    assert_eq!(
        text_at(&body, "/messages/1/content/0/text"),
        Some("working")
    );
    assert_eq!(text_at(&body, "/messages/2/role"), Some("user"));
    assert_eq!(text_at(&body, "/messages/2/content"), Some("what now?"));
}

fn assert_executor_second(request: &Request) {
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("x-api-key: sk-upstream")
    );
    assert!(!request.body.contains("advisor_20260301"));
    let body = body_json(request);
    assert_eq!(
        body.pointer("/max_tokens").and_then(JsonValue::as_u64),
        Some(32_u64)
    );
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
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            TOOL_USE_REPLY,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&support::anthropic_config(&api_base));
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter::new(&state),
    };
    let request = continuation_request("messages-test", &format!("[{SKILL_TOOL}]"), 64_u64);
    let response = timeout(SERVING_TIMEOUT, continuation.create(&request))
        .await
        .unwrap()
        .unwrap();
    let rendered = rendered_response(response);
    assert_eq!(text_at(&rendered, "/id"), Some("msg_tool"));
    assert_eq!(text_at(&rendered, "/stop_reason"), Some("tool_use"));
    assert_eq!(text_at(&rendered, "/content/1/type"), Some("tool_use"));
    assert_eq!(
        text_at(&rendered, "/content/1/name"),
        Some("litellm_skill_demo")
    );
    assert_eq!(text_at(&rendered, "/content/1/input/query"), Some("x"));
    assert_anthropic_request(&upstream.finish().unwrap());
}

#[tokio::test]
async fn skills_continuation_runs_minimax_advisor_loop_with_skill_tool() {
    let (executor, advisor) = start_advisor_servers().await;
    let config = advisor_config(
        &format!("http://{}", executor.address),
        &format!("http://{}", advisor.address),
    );
    let state = state_for(&config);
    let continuation = MessagesDispatchContinuation {
        dispatch: MessagesDispatchAdapter::new(&state),
    };
    let request = continuation_request(
        "messages-test",
        &format!("[{SKILL_TOOL},{ADVISOR_TOOL}]"),
        32_u64,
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
