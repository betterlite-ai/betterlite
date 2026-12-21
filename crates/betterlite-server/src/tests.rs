#![cfg(test)]
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::{ServerInputs, StartupOutputs};
use crate::server::run;
use crate::server::test_support::port_in_line;
use crate::server::tests::run_with_listener;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use futures_util::future::join_all;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;
#[tokio::test]
async fn run_serves_requests_with_the_chat_executor_it_was_given() {
    let (listener, port) = bind_listener().await;
    let environment = BTreeMap::new();
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    let config = loader
        .load("model_list:\n  - {model_name: g, litellm_params: {model: replicate/m}}\n")
        .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let mut server = JoinSet::new();
    server.spawn(run_with_listener(inputs(config, chat), listener));
    let answer = timeout(Duration::from_secs(30), post_chat_once_listening(port))
        .await
        .expect("the server did not answer within 30 seconds");
    assert!(answer.starts_with("HTTP/1.1 501"), "{answer}");
    assert!(
        server.try_join_next().is_none(),
        "run stopped while it should serve"
    );
    server.abort_all();
}

#[tokio::test]
async fn run_on_port_zero_logs_the_port_it_listens_on() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let _installed = set_default(subscriber);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut server = JoinSet::new();
    server.spawn(run(inputs(config, chat)));
    let started = Instant::now();
    let port = loop {
        let lines = fs::read_to_string(log.path()).unwrap();
        if let Some(port) = lines.lines().find_map(port_in_line) {
            break port;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "no listening line: {lines}"
        );
        sleep(Duration::from_millis(10)).await;
    };
    assert_ne!(port, 0_u16);
    let answer = post(port, "/v1/chat/completions", CHAT_BODY).await;
    assert!(answer.starts_with("HTTP/1.1 "), "{answer}");
    server.abort_all();
}

async fn post_chat_once_listening(port: u16) -> String {
    let mut connected = TcpStream::connect(("127.0.0.1", port)).await;
    while connected.is_err() {
        sleep(Duration::from_millis(10)).await;
        connected = TcpStream::connect(("127.0.0.1", port)).await;
    }
    let mut stream = connected.unwrap();
    let body = r#"{"model":"g","messages":[]}"#;
    let request = format!(
        "POST /chat/completions HTTP/1.1\r\nhost: x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}
const CHAT_ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"up","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const EMBEDDING_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1,0.2],"index":0}],"model":"up","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
const FIRST_FRAME: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"g\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"}}]}\n\n";
const SECOND_FRAME: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"g\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"second\"}}]}\n\n";
const CHAT_BODY: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}]}"#;
const STREAM_BODY: &str = r#"{"model":"g","messages":[],"stream":true}"#;

fn pipeline_config(base: &str) -> Config {
    let source = format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_base: '{base}', api_key: k, timeout: 10}}}}\n"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

// no database backs these servers, so a reservation would have nothing to settle against
fn inputs(mut config: Config, chat: ChatExecutor) -> ServerInputs {
    config
        .sections
        .budget_admission_handoff
        .disable_budget_reservation = true;
    ServerInputs {
        config,
        chat,
        host: "127.0.0.1".to_owned(),
        port: 0,
        startup: StartupOutputs::in_memory().unwrap(),
    }
}

async fn bind_listener() -> (TcpListener, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn boot(config: Config, listener: TcpListener, tasks: &mut JoinSet<()>) {
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(7)).unwrap();
    tasks.spawn(async move {
        let serving = Box::pin(run_with_listener(inputs(config, chat), listener));
        let _served = timeout(Duration::from_secs(30), serving).await;
    });
}

async fn read_request(stream: &mut TcpStream) -> String {
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        received.push(stream.read_u8().await.unwrap());
    }
    let head = String::from_utf8(received).unwrap();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.unwrap();
    head
}

async fn serve_json(listener: TcpListener, count: usize) {
    for _request in 0..count {
        let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(30), listener.accept()).await
        else {
            return;
        };
        let head = read_request(&mut stream).await;
        let answer = if head.starts_with("POST /v1/embeddings") {
            EMBEDDING_ANSWER
        } else {
            CHAT_ANSWER
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
            answer.len()
        );
        let _written = stream.write_all(response.as_bytes()).await;
        let _closed = stream.shutdown().await;
    }
}

async fn connect(port: u16) -> TcpStream {
    let mut connected = TcpStream::connect(("127.0.0.1", port)).await;
    while connected.is_err() {
        sleep(Duration::from_millis(10)).await;
        connected = TcpStream::connect(("127.0.0.1", port)).await;
    }
    connected.unwrap()
}

async fn post(port: u16, path: &str, body: &str) -> String {
    let mut stream = connect(port).await;
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response
}

async fn read_until(stream: &mut TcpStream, received: &mut Vec<u8>, needle: &str) {
    while !received
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
    {
        let mut buffer = [0_u8; 4096];
        let read = timeout(Duration::from_secs(30), stream.read(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert!(read > 0, "the stream closed before {needle}");
        received.extend_from_slice(&buffer[..read]);
    }
}

async fn paused_upstream(
    listener: TcpListener,
    advance: oneshot::Receiver<()>,
    closed: oneshot::Sender<()>,
) {
    let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(30), listener.accept()).await else {
        return;
    };
    let _head = read_request(&mut stream).await;
    let _head_written = stream
        .write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 10000\r\n\r\n",
        )
        .await;
    let _first = stream.write_all(FIRST_FRAME.as_bytes()).await;
    advance.await.unwrap();
    let _second = stream.write_all(SECOND_FRAME.as_bytes()).await;
    let eof = timeout(Duration::from_secs(30), stream.read_u8())
        .await
        .unwrap();
    assert_eq!(eof.unwrap_err().kind(), ErrorKind::UnexpectedEof);
    closed.send(()).unwrap();
}

async fn failing_upstream(listener: TcpListener) {
    let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(30), listener.accept()).await else {
        return;
    };
    let _head = read_request(&mut stream).await;
    let body = r#"{"error":{"message":"upstream exploded","type":"server_error","code":"500"}}"#;
    let response = format!(
        "HTTP/1.1 500 X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _written = stream.write_all(response.as_bytes()).await;
    let _closed = stream.shutdown().await;
}

#[rstest]
#[case::chat_completion("/v1/chat/completions", CHAT_BODY, "\"content\":\"hi\"")]
#[case::embedding(
    "/v1/embeddings",
    r#"{"model":"g","input":"hello"}"#,
    "\"embedding\":[0.1,0.2]"
)]
#[tokio::test]
async fn call_dispatch_tests_behavior(
    #[case] path: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", upstream.local_addr().unwrap());
    let (listener, port) = bind_listener().await;
    let mut tasks = JoinSet::new();
    boot(pipeline_config(&base), listener, &mut tasks);
    tasks.spawn(serve_json(upstream, 1));
    let answer = post(port, path, body).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.contains(expected), "{answer}");
    tasks.shutdown().await;
}

#[tokio::test]
async fn real_server_stream_cancellation_tests_behavior() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", upstream.local_addr().unwrap());
    let (listener, port) = bind_listener().await;
    let mut tasks = JoinSet::new();
    boot(pipeline_config(&base), listener, &mut tasks);
    let (advance, resumed) = oneshot::channel();
    let (closed, disconnected) = oneshot::channel();
    tasks.spawn(paused_upstream(upstream, resumed, closed));
    let mut client = connect(port).await;
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{STREAM_BODY}",
        STREAM_BODY.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut received = Vec::new();
    read_until(&mut client, &mut received, FIRST_FRAME).await;
    advance.send(()).unwrap();
    read_until(&mut client, &mut received, SECOND_FRAME).await;
    drop(client);
    timeout(Duration::from_secs(30), disconnected)
        .await
        .unwrap()
        .unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn real_server_streamed_failure_tests_behavior() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", upstream.local_addr().unwrap());
    let (listener, port) = bind_listener().await;
    let mut tasks = JoinSet::new();
    boot(pipeline_config(&base), listener, &mut tasks);
    tasks.spawn(failing_upstream(upstream));
    let answer = post(port, "/v1/chat/completions", STREAM_BODY).await;
    assert!(answer.starts_with("HTTP/1.1 500"), "{answer}");
    assert!(answer.contains("\"code\":\"500\""), "{answer}");
    tasks.shutdown().await;
}

#[tokio::test]
async fn real_server_batch_tests_behavior() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", upstream.local_addr().unwrap());
    let (listener, port) = bind_listener().await;
    let mut tasks = JoinSet::new();
    boot(pipeline_config(&base), listener, &mut tasks);
    tasks.spawn(serve_json(upstream, 4));
    let posts = [
        post(port, "/v1/chat/completions", CHAT_BODY),
        post(port, "/v1/chat/completions", CHAT_BODY),
        post(port, "/v1/chat/completions", CHAT_BODY),
        post(port, "/v1/chat/completions", CHAT_BODY),
    ];
    let answers = join_all(posts).await;
    assert_eq!(answers.len(), 4);
    assert!(
        answers
            .iter()
            .all(|answer| answer.starts_with("HTTP/1.1 200"))
    );
    assert!(
        answers
            .iter()
            .all(|answer| answer.contains("\"content\":\"hi\""))
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn model_window_is_422() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings:\n  master_key: sk-test-master\n")
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new());
    let request = Request::get("/model/deprecations?warn_within_days=abc")
        .header("authorization", "Bearer sk-test-master")
        .body(Body::empty())
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        body.as_ref(),
        br#"{"detail":[{"type":"int_parsing","loc":["query","warn_within_days"],"msg":"Input should be a valid integer, unable to parse string as an integer"}]}"#
    );
}

#[tokio::test]
async fn key_service_detail_is_500() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings:\n  master_key: sk-test-master\n")
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new())
        .layer(Extension(TaskTracker::new()));
    let request = Request::post("/key/service-account/generate")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        body.as_ref(),
        br#"{"detail":{"error":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}}"#
    );
}

#[tokio::test]
async fn callback_body_is_422() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings:\n  master_key: sk-test-master\n")
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new());
    let request = Request::post("/team/team-1/callback")
        .header("authorization", "Bearer sk-test-master")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"callback_name":"langfuse","callback_vars":[]}"#,
        ))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        body.as_ref(),
        br#"{"detail":[{"type":"value_error","loc":["body"],"msg":"Input should be a valid dictionary"}]}"#
    );
}
