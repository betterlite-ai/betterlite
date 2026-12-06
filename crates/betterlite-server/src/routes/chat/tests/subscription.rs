use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::header;

const SOURCE: &str = "model_list:\n  - {model_name: g, litellm_params: {model: github_copilot/gpt-4o, timeout: 30}}\n";
const CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"temperature":0.2}"#;
const STREAM_CHAT: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const REPLY: &str = r#"{"id":"chatcmpl-route","object":"chat.completion","created":7,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello from copilot"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const STREAM: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";

#[derive(Deserialize)]
struct Reply {
    object: String,
    model: String,
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    content: Option<String>,
}

fn token_environment(root: &Path) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            String::from("CHATGPT_TOKEN_DIR"),
            root.join("chatgpt")
                .to_str()
                .expect("a UTF-8 path")
                .to_owned(),
        ),
        (
            String::from("GITHUB_COPILOT_TOKEN_DIR"),
            root.join("copilot")
                .to_str()
                .expect("a UTF-8 path")
                .to_owned(),
        ),
    ])
}

fn copilot_key(root: &Path, token: &str, api_base: &str) {
    let directory = root.join("copilot");
    fs::create_dir_all(&directory).expect("the Copilot token dir");
    // 2100-01-01T00:00:00Z, far past any test run
    let key = format!(
        "{{\"token\":\"{token}\",\"expires_at\":4102444800,\"endpoints\":{{\"api\":\"{api_base}\"}}}}"
    );
    fs::write(directory.join("api-key.json"), key).expect("the key file");
}

// the booted chat router over one config; the state's runtime reads the token files above
fn booted(
    config: &Config,
    executor: ChatExecutor,
    environment: &BTreeMap<String, String>,
) -> Router {
    let shared_state = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment.clone(),
    )
    .expect("shared");
    let state = ServerState::new(config, Arc::new(executor), Arc::new(shared_state));
    let calls = ChatCalls::new(config, Arc::clone(&state.executor), &state).expect("calls");
    chat_routes_with_call_id(Arc::new(calls), false).expect("routes")
}

async fn upstream(listener: TcpListener, headers: &str, body: &str) -> String {
    let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(5), listener.accept()).await else {
        return String::new();
    };
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        let Ok(byte) = stream.read_u8().await else {
            return String::from_utf8(received).unwrap_or_default();
        };
        received.push(byte);
    }
    let mut payload = vec![0_u8; 16 * 1024];
    let read = stream.read(&mut payload).await.unwrap_or(0);
    payload.truncate(read);
    received.extend(payload);
    let answer = format!(
        "HTTP/1.1 200 OK\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _written = stream.write_all(answer.as_bytes()).await;
    String::from_utf8(received).unwrap_or_default()
}

struct Inputs {
    request: &'static str,
    reply_headers: &'static str,
    reply_body: &'static str,
    streamed: bool,
}

const fn inputs(streamed: bool) -> Inputs {
    if streamed {
        return Inputs {
            request: STREAM_CHAT,
            reply_headers: "content-type: text/event-stream\r\n",
            reply_body: STREAM,
            streamed: true,
        };
    }
    Inputs {
        request: CHAT,
        reply_headers: "content-type: application/json\r\n",
        reply_body: REPLY,
        streamed: false,
    }
}

fn settle(given: &Inputs, served: &str, status: u16, headers: &HeaderMap, body: Vec<u8>) {
    assert_eq!(status, 200, "{served}");
    let lowered = served.to_lowercase();
    assert!(
        served.starts_with("POST /chat/completions HTTP/1.1"),
        "{served}"
    );
    assert!(
        lowered.contains("authorization: bearer copilot-key"),
        "{served}"
    );
    assert!(
        lowered.contains("copilot-integration-id: vscode-chat"),
        "{served}"
    );
    if given.streamed {
        assert_eq!(
            header(headers, "content-type"),
            Some("text/event-stream; charset=utf-8")
        );
        let text = String::from_utf8(body).expect("stream text");
        assert!(text.contains("hello"), "{text}");
        assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
        return;
    }
    let reply: Reply = serde_json::from_slice(&body).expect("reply");
    assert_eq!(reply.object, "chat.completion");
    assert_eq!(reply.model, "g");
    assert_eq!(
        reply.choices[0].message.content.as_deref(),
        Some("hello from copilot")
    );
}

async fn run(streamed: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let root = tempfile::tempdir().expect("a temp dir");
    copilot_key(root.path(), "copilot-key", &base);
    let environment = token_environment(root.path());
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(SOURCE)
    .expect("config");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("executor");
    let router = booted(&config, executor, &environment);
    let given = inputs(streamed);
    let built = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(given.request.to_owned()))
        .expect("request");
    let served = upstream(listener, given.reply_headers, given.reply_body);
    let (sent, answered) = tokio::join!(served, router.oneshot(built));
    let response = answered.expect("response");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body")
        .to_vec();
    settle(&given, &sent, status, &headers, body);
}

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
#[tokio::test]
async fn subscription_chat_reaches_the_state_runtime(#[case] streamed: bool) {
    run(streamed).await;
}
