use std::collections::BTreeMap;
use std::fs::{File, read_to_string};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply as http_reply;
use betterlite_http_fixture::server::serve;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::set_default;

use crate::routes::chat::call_hooks::tests::{hooked_app, posted};
use crate::routes::chat::chat_routes_with_call_id;
use crate::server::chat_setup::chat_executor;

use super::{Exchange, header};

const CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"temperature":0.2}"#;
const STREAM_CHAT: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const IMAGE_CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":[{"type":"text","text":"what is this"},{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]}]}"#;
const THINKING_CHAT: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"thinking":{"type":"enabled"}}"#;
const SEED_CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"seed":42}"#;
const MINIMAX_REPLY: &str = r#"{"id":"chat-minimax","object":"chat.completion","created":1700000000,"model":"MiniMax-M2","service_tier":"default","choices":[{"index":0,"message":{"role":"assistant","content":"hello over minimax"},"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const GIGACHAT_REPLY: &str = r#"{"id":"chat-gigachat","created":1700000000,"model":"GigaChat-2","choices":[{"index":0,"message":{"role":"assistant","content":"hello over gigachat"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;
const GIGACHAT_UNTIMED_REPLY: &str = r#"{"id":"chat-untimed","model":"GigaChat-2","choices":[{"index":0,"message":{"role":"assistant","content":"hello untimed"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const GIGACHAT_ERROR: &str = r#"{"message":"the model is overloaded","status":500}"#;
const MINIMAX_STREAM: &str = concat!(
    r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"MiniMax-M2","choices":[{"index":0,"delta":{"content":"hi from minimax"}}]}"#,
    "\n\n",
    "data: [DONE]\n\n",
);
const GIGACHAT_STREAM: &str = concat!(
    r#"data: {"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}],"created":1700000000,"model":"GigaChat-2"}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"created":1700000000,"model":"GigaChat-2","usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

struct Answer<'body> {
    status: u16,
    headers: &'static str,
    body: &'body str,
}

#[derive(Deserialize)]
struct Reply {
    object: String,
    model: String,
    created: i64,
    choices: Vec<ReplyChoice>,
}

#[derive(Deserialize)]
struct ErrorReply {
    error: ErrorFields,
}

#[derive(Deserialize)]
struct ErrorFields {
    code: String,
}

#[derive(Deserialize)]
struct ReplyChoice {
    message: ReplyMessage,
}

#[derive(Deserialize)]
struct ReplyMessage {
    content: Option<String>,
}

struct Recorded {
    path: String,
    head: String,
    body: Vec<u8>,
}

// the booted chat router over one loaded config, with the regional runtime the anthropic helper builds
fn booted(config: &Config, environment: &BTreeMap<String, String>) -> Router {
    let executor = chat_executor(config, environment, StdRng::seed_from_u64(3)).expect("executor");
    let calls = super::anthropic::calls(config, executor, environment);
    chat_routes_with_call_id(Arc::new(calls), false).expect("routes")
}

fn source(api_base: &str, model: &str, extra: &str) -> String {
    format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: {model}, api_base: '{api_base}'{extra}, timeout: 30}}, model_info: {{id: dep-regional}}}}\n"
    )
}

fn reply(body: &str) -> Answer<'_> {
    Answer {
        status: 200,
        headers: "content-type: application/json\r\nx-request-id: req-regional\r\n",
        body,
    }
}

fn stream_reply(body: &str) -> Answer<'_> {
    Answer {
        status: 200,
        headers: "content-type: text/event-stream\r\nx-request-id: req-stream\r\n",
        body,
    }
}

// The request as the provider sent it: the head text and the body bytes its content-length declares.
async fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let text = String::from_utf8(head).ok()?;
    let length = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.ok()?;
    Some((text, body))
}

async fn provider(listener: TcpListener, answer: Answer<'_>) -> String {
    let Ok(Ok((mut stream, _))) = timeout(Duration::from_secs(1), listener.accept()).await else {
        return String::new();
    };
    let Some((head, body)) = read_request(&mut stream).await else {
        return String::new();
    };
    let sent = format!("{head}{}", String::from_utf8(body).unwrap_or_default());
    let response = format!(
        "HTTP/1.1 {} X\r\n{}content-length: {}\r\n\r\n{}",
        answer.status,
        answer.headers,
        answer.body.len(),
        answer.body
    );
    let _written = stream.write_all(response.as_bytes()).await;
    sent
}

// One case's request: the deployment its config builds, the environment it reads and the body the route receives.
struct Call<'call> {
    model: &'call str,
    suffix: &'call str,
    extra: &'call str,
    environment: &'call BTreeMap<String, String>,
    request: &'call str,
}

async fn exchange(call: Call<'_>, answer: Answer<'_>) -> Exchange {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}{}", listener.local_addr().unwrap(), call.suffix);
    let config_source = source(&base, call.model, call.extra);
    let router = {
        let config = ConfigLoader {
            lookup: call.environment.clone(),
        }
        .load(&config_source)
        .unwrap();
        booted(&config, call.environment)
    };
    let built = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(call.request.to_owned()))
        .unwrap();
    let upstream = Box::pin(provider(listener, answer));
    let (sent, answered) = tokio::join!(upstream, Box::pin(router.oneshot(built)));
    let response = answered.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    Exchange {
        status,
        headers,
        body,
        sent,
        base,
    }
}

// One GigaChat chat call through the route, against the answer the provider sends.
async fn gigachat_exchange(environment: &BTreeMap<String, String>, answer: Answer<'_>) -> Exchange {
    exchange(
        Call {
            model: "gigachat/GigaChat-2",
            suffix: "/api/v1",
            extra: "",
            environment,
            request: CHAT,
        },
        answer,
    )
    .await
}

async fn post(router: Router, request: &str) -> (u16, Vec<u8>) {
    let built = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(request.to_owned()))
        .unwrap();
    let response = router.oneshot(built).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

// The upstream a GigaChat call reaches: an uploader's OAuth token, the image id for /files, and the chat reply.
async fn gigachat_upstream(listener: TcpListener, seen: Arc<Mutex<Vec<Recorded>>>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        loop {
            let Some((head, body)) = read_request(&mut stream).await else {
                break;
            };
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or_default()
                .to_owned();
            let answer = if path.ends_with("/oauth") {
                r#"{"access_token":"oauth-token","expires_at":4102444800000}"#
            } else if path.ends_with("/files") {
                r#"{"id":"file-1"}"#
            } else {
                GIGACHAT_REPLY
            };
            seen.lock().unwrap().push(Recorded { path, head, body });
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{answer}",
                answer.len()
            );
            if stream.write_all(response.as_bytes()).await.is_err() {
                break;
            }
        }
    }
}

// The client's view of a buffered chat answer: OpenAI's body naming the model it asked for.
fn assert_buffered_reply(answered: &Exchange, content: &str) {
    assert_eq!(answered.status, 200);
    let body: Reply = serde_json::from_slice(&answered.body).unwrap();
    assert_eq!(body.object, "chat.completion");
    assert_eq!(body.model, "g");
    assert_eq!(body.choices[0].message.content.as_deref(), Some(content));
    assert_eq!(
        header(&answered.headers, "x-litellm-model-api-base"),
        Some(answered.base.as_str())
    );
    // A buffered call carries no usage stream_options; only a streaming call adds them.
    assert!(
        !answered.sent.contains("stream_options"),
        "{}",
        answered.sent
    );
}

// The client's view of a streamed chat answer: SSE data frames that end with [DONE] and carry each needle.
fn assert_stream_reply(answered: &Exchange, needles: &[&str]) {
    assert_eq!(answered.status, 200);
    assert_eq!(
        header(&answered.headers, "content-type"),
        Some("text/event-stream; charset=utf-8")
    );
    let text = String::from_utf8(answered.body.clone()).unwrap();
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    for needle in needles {
        assert!(text.contains(*needle), "{text}");
    }
}

// The request the provider received: the head's start line and every needle of the call it should carry.
fn assert_sent(answered: &Exchange, start: &str, needles: &[&str]) {
    assert!(answered.sent.starts_with(start), "{}", answered.sent);
    for needle in needles {
        assert!(answered.sent.contains(*needle), "{}", answered.sent);
    }
}

async fn test_minimax_buffered() {
    let environment = BTreeMap::new();
    let answered = exchange(
        Call {
            model: "minimax/MiniMax-M2",
            suffix: "/v1",
            extra: ", api_key: route-key",
            environment: &environment,
            request: CHAT,
        },
        reply(MINIMAX_REPLY),
    )
    .await;
    assert_buffered_reply(&answered, "hello over minimax");
    // LiteLLM's handler builds an empty choice-level map and leaves the message without one
    let body = String::from_utf8(answered.body.clone()).unwrap();
    assert!(
        body.contains(
            r#""message":{"role":"assistant","content":"hello over minimax"},"finish_reason":"stop","provider_specific_fields":{}"#
        ),
        "{body}"
    );
    // The reply's top-level extras have no passthrough in the shared client shape, as docs/deviations/B10230.yaml records.
    assert!(!body.contains("service_tier"), "{body}");
    assert_eq!(
        header(&answered.headers, "llm_provider-x-request-id"),
        Some("req-regional")
    );
    assert_sent(
        &answered,
        "POST /v1/chat/completions",
        &[
            "authorization: Bearer route-key",
            "\"model\":\"MiniMax-M2\"",
            "\"temperature\":0.2",
            "\"stream\":false",
        ],
    );
}

// The proxy pre-call step asks MiniMax for usage before the transport sees the request.
async fn test_minimax_stream() {
    let headers = [("content-type", "text/event-stream")];
    let answer = http_reply("200 OK", &headers, MINIMAX_STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _hooks) = hooked_app("minimax/MiniMax-M2", upstream.address, "").await;
    let body = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    let request = posted("/v1/chat/completions", body);
    let (parts, stream) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(stream, 1 << 20).await.unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let sent = upstream.finish().unwrap();
    let answered = Exchange {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: bytes.to_vec(),
        sent: format!("{}{}", sent.head, sent.body),
        base,
    };
    assert_stream_reply(&answered, &[r#""content":"hi from minimax""#]);
    let options = r#""stream_options":{"include_usage":true}"#;
    let fields = [r#""stream":true"#, options];
    assert_sent(&answered, "POST /v1/chat/completions", &fields);
}

// LiteLLM's _complete_minimax reads MINIMAX_API_KEY, never the OpenAI chain the deployment resolver fills in
async fn test_minimax_own_key() {
    let environment = BTreeMap::from([
        (
            String::from("OPENAI_API_KEY"),
            String::from("openai-env-key"),
        ),
        (
            String::from("MINIMAX_API_KEY"),
            String::from("minimax-env-key"),
        ),
    ]);
    let answered = exchange(
        Call {
            model: "minimax/MiniMax-M2",
            suffix: "/v1",
            extra: "",
            environment: &environment,
            request: CHAT,
        },
        reply(MINIMAX_REPLY),
    )
    .await;
    assert_eq!(answered.status, 200);
    assert!(
        answered
            .sent
            .contains("authorization: Bearer minimax-env-key"),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains("openai-env-key"),
        "{}",
        answered.sent
    );
}

// The environment a MiniMax deployment reads its key and base from, beside the OpenAI chain it must not inherit.
fn minimax_environment(base: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("MINIMAX_API_BASE"), base.to_owned()),
        (
            String::from("MINIMAX_API_KEY"),
            String::from("minimax-env-key"),
        ),
        (
            String::from("OPENAI_API_KEY"),
            String::from("openai-env-key"),
        ),
        (
            String::from("OPENAI_API_BASE"),
            String::from("http://127.0.0.1:1/openai"),
        ),
    ])
}

// The environment a GigaChat deployment reads its token from.
fn gigachat_environment() -> BTreeMap<String, String> {
    BTreeMap::from([(
        String::from("GIGACHAT_ACCESS_TOKEN"),
        String::from("route-token"),
    )])
}

// A base only MINIMAX_API_BASE sets stays out of the deployment, so the route reports it empty as docs/deviations/B10230.yaml says.
async fn test_minimax_env_base() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let environment = minimax_environment(&base);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list:\n  - {model_name: g, litellm_params: {model: minimax/MiniMax-M2, timeout: 30}, model_info: {id: dep-regional}}\n")
    .unwrap();
    let router = booted(&config, &environment);
    let built = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(CHAT.to_owned()))
        .unwrap();
    let upstream = Box::pin(provider(listener, reply(MINIMAX_REPLY)));
    let (sent, answered) = tokio::join!(upstream, Box::pin(router.oneshot(built)));
    let response = answered.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(
        header(response.headers(), "x-litellm-model-api-base"),
        Some("")
    );
    assert!(sent.starts_with("POST /v1/chat/completions"), "{sent}");
    assert!(
        sent.contains("authorization: Bearer minimax-env-key"),
        "{sent}"
    );
    assert!(!sent.contains("openai-env-key"), "{sent}");
}

// LiteLLM's minimax config adds thinking when the cost map says the model reasons, and MiniMax-M2 does.
async fn test_minimax_thinking() {
    let environment = BTreeMap::new();
    let answered = exchange(
        Call {
            model: "minimax/MiniMax-M2",
            suffix: "/v1",
            extra: ", api_key: route-key",
            environment: &environment,
            request: THINKING_CHAT,
        },
        reply(MINIMAX_REPLY),
    )
    .await;
    assert_eq!(answered.status, 200);
    assert!(
        answered.sent.contains(r#""thinking":{"type":"enabled"}"#),
        "{}",
        answered.sent
    );
}

async fn test_gigachat_buffered() {
    let environment = gigachat_environment();
    let answered = exchange(
        Call {
            model: "gigachat/GigaChat-2",
            suffix: "/api/v1",
            extra: "",
            environment: &environment,
            request: CHAT,
        },
        reply(GIGACHAT_REPLY),
    )
    .await;
    assert_buffered_reply(&answered, "hello over gigachat");
    // LiteLLM's GigaChat transform gives neither the choice nor the message a provider_specific_fields
    let body = String::from_utf8(answered.body.clone()).unwrap();
    assert!(!body.contains("provider_specific_fields"), "{body}");
    // GigaChatConfig.transform_response builds its reply without the upstream headers, so none is forwarded
    assert!(
        header(&answered.headers, "llm_provider-content-type").is_none(),
        "{:?}",
        answered.headers
    );
    assert_sent(
        &answered,
        "POST /api/v1/chat/completions",
        &[
            "authorization: Bearer route-token",
            "\"model\":\"GigaChat-2\"",
            "\"temperature\":0.2",
            "\"stream\":false",
        ],
    );
}

async fn test_gigachat_stream() {
    let environment = gigachat_environment();
    let answered = exchange(
        Call {
            model: "gigachat/GigaChat-2",
            suffix: "/api/v1",
            extra: "",
            environment: &environment,
            request: STREAM_CHAT,
        },
        stream_reply(GIGACHAT_STREAM),
    )
    .await;
    assert_stream_reply(
        &answered,
        &[
            "\"content\":\"hello\"",
            "\"object\":\"chat.completion.chunk\"",
        ],
    );
    assert_sent(
        &answered,
        "POST /api/v1/chat/completions",
        &["\"stream\":true"],
    );
}

// _check_valid_arg answers 400 naming a field GigaChat's own list does not carry, before any call goes out.
async fn test_gigachat_seed_refused() {
    let environment = BTreeMap::new();
    let router = {
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(&source(
            "http://127.0.0.1:1/api/v1",
            "gigachat/GigaChat-2",
            "",
        ))
        .unwrap();
        booted(&config, &environment)
    };
    let (status, body) = post(router, SEED_CHAT).await;
    assert_eq!(status, 400);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("seed"), "{text}");
}

// The deployment's additional_drop_params takes a name with it before the mapping: temperature never reaches the body.
async fn test_gigachat_temperature_dropped() {
    let environment = gigachat_environment();
    let answered = exchange(
        Call {
            model: "gigachat/GigaChat-2",
            suffix: "/api/v1",
            extra: ", additional_drop_params: [temperature]",
            environment: &environment,
            request: CHAT,
        },
        reply(GIGACHAT_REPLY),
    )
    .await;
    assert_eq!(answered.status, 200);
    assert!(
        !answered.sent.contains("\"temperature\""),
        "{}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"model\":\"GigaChat-2\""),
        "{}",
        answered.sent
    );
}

// LiteLLM's GigaChat transform stamps the reply with the time of the call when the provider sent none.
async fn test_gigachat_stamps_a_missing_created() {
    let environment = gigachat_environment();
    let answered = exchange(
        Call {
            model: "gigachat/GigaChat-2",
            suffix: "/api/v1",
            extra: "",
            environment: &environment,
            request: CHAT,
        },
        reply(GIGACHAT_UNTIMED_REPLY),
    )
    .await;
    assert_eq!(answered.status, 200);
    let body: Reply = serde_json::from_slice(&answered.body).unwrap();
    assert!(body.created >= 1_700_000_000, "{}", body.created);
}

// The GigaChat arm hands the provider's error status back to the client as its own error code.
async fn test_gigachat_error_status() {
    let environment = gigachat_environment();
    let answered = exchange(
        Call {
            model: "gigachat/GigaChat-2",
            suffix: "/api/v1",
            extra: "",
            environment: &environment,
            request: CHAT,
        },
        Answer {
            status: 500,
            headers: "content-type: application/json\r\n",
            body: GIGACHAT_ERROR,
        },
    )
    .await;
    assert_eq!(answered.status, 500);
    let body: ErrorReply = serde_json::from_slice(&answered.body).unwrap();
    assert_eq!(body.error.code, "500");
}

// GigaChat's post_call fires only on an error: the failed call writes the raw response, a successful one posts nothing.
#[tokio::test]
async fn gigachat_posts_only_on_an_error() {
    let environment = gigachat_environment();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .with_writer(Arc::new(File::create(&path).unwrap()))
        .finish();
    let _guard = set_default(subscriber);
    let error = Answer {
        status: 500,
        headers: "content-type: application/json\r\n",
        body: GIGACHAT_ERROR,
    };
    let failed = gigachat_exchange(&environment, error).await;
    assert_eq!(failed.status, 500);
    let failed_log = read_to_string(&path).unwrap();
    assert!(
        failed_log.contains("the model is overloaded"),
        "{failed_log}"
    );
    let failed_posts = failed_log.matches("RAW RESPONSE").count();
    assert!(failed_posts > 0, "{failed_log}");
    let answered = gigachat_exchange(&environment, reply(GIGACHAT_REPLY)).await;
    assert_eq!(answered.status, 200);
    let written = read_to_string(&path).unwrap();
    assert_eq!(
        written.matches("RAW RESPONSE").count(),
        failed_posts,
        "{written}"
    );
    assert!(!written.contains("hello over gigachat"), "{written}");
}

// Two requests to one deployment with the same data URL image: the uploader caches the file id, so only the first uploads.
async fn test_gigachat_image_reuse() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = JoinSet::new();
    tasks.spawn(gigachat_upstream(listener, Arc::clone(&seen)));
    let environment = gigachat_environment();
    let router = {
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(&source(&base, "gigachat/GigaChat-2", ""))
        .unwrap();
        booted(&config, &environment)
    };
    let (first_status, _first_body) = post(router.clone(), IMAGE_CHAT).await;
    assert_eq!(first_status, 200);
    let (second_status, _second_body) = post(router, IMAGE_CHAT).await;
    assert_eq!(second_status, 200);
    tasks.abort_all();
    let records = seen.lock().unwrap();
    assert_one_upload_and_reuse(&records);
}

// The traffic the upstream saw: one /files upload, then two chats that both carry the id that upload returned.
fn assert_one_upload_and_reuse(records: &[Recorded]) {
    let uploads = records
        .iter()
        .filter(|entry| entry.path.ends_with("/files"))
        .count();
    let chats: Vec<&Recorded> = records
        .iter()
        .filter(|entry| entry.path.ends_with("/chat/completions"))
        .collect();
    let paths: Vec<&str> = records.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(uploads, 1, "{paths:?}");
    assert_eq!(chats.len(), 2, "{paths:?}");
    assert!(
        chats[0].head.starts_with("POST /api/v1/chat/completions"),
        "{}",
        chats[0].head
    );
    assert!(
        chats[0].head.contains("authorization: Bearer route-token"),
        "{}",
        chats[0].head
    );
    let first = String::from_utf8(chats[0].body.clone()).unwrap();
    let second = String::from_utf8(chats[1].body.clone()).unwrap();
    assert!(first.contains("\"attachments\":[\"file-1\"]"), "{first}");
    assert!(second.contains("\"attachments\":[\"file-1\"]"), "{second}");
}

// The uploader reads the deployment key validate_environment resolved, never the GIGACHAT_CREDENTIALS fallback.
async fn test_gigachat_image_uses_the_deployment_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}/api/v1");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = JoinSet::new();
    tasks.spawn(gigachat_upstream(listener, Arc::clone(&seen)));
    let environment = BTreeMap::from([
        (
            String::from("GIGACHAT_AUTH_URL"),
            format!("http://{address}/oauth"),
        ),
        (
            String::from("GIGACHAT_CREDENTIALS"),
            String::from("env-credentials"),
        ),
    ]);
    let router = {
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(&source(
            &base,
            "gigachat/GigaChat-2",
            ", api_key: deployment-key",
        ))
        .unwrap();
        booted(&config, &environment)
    };
    let (status, _body) = post(router, IMAGE_CHAT).await;
    assert_eq!(status, 200);
    tasks.abort_all();
    let records = seen.lock().unwrap();
    assert_deployment_key_and_one_upload(&records);
}

// The traffic the upstream saw: the OAuth call carried the deployment key, and exactly one /files upload went out.
fn assert_deployment_key_and_one_upload(records: &[Recorded]) {
    let asked = records.iter().any(|entry| entry.path.ends_with("/oauth"));
    assert!(asked, "the call asked for a token");
    for request in records
        .iter()
        .filter(|entry| entry.path.ends_with("/oauth"))
    {
        assert!(
            request.head.contains("authorization: Basic deployment-key"),
            "{}",
            request.head
        );
        assert!(
            !request.head.contains("env-credentials"),
            "{}",
            request.head
        );
    }
    let uploads = records
        .iter()
        .filter(|entry| entry.path.ends_with("/files"))
        .count();
    assert_eq!(uploads, 1);
}

// dashscope/ is built now, so a refused connection is the route's 500, not the old 501.
async fn test_unreachable_slug() {
    let environment = BTreeMap::new();
    let router = {
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(&source("http://127.0.0.1:1/v1", "dashscope/qwen-max", ""))
        .unwrap();
        booted(&config, &environment)
    };
    let (status, body) = post(router, CHAT).await;
    assert_eq!(status, 500);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("internal_server_error"), "{text}");
}

#[derive(Clone, Copy)]
enum Scenario {
    MinimaxBuffered,
    MinimaxStream,
    MinimaxOwnKey,
    MinimaxThinking,
    GigachatBuffered,
    GigachatStream,
    GigachatImageReuse,
    GigachatImageKey,
    GigachatSeed,
    GigachatDropTemperature,
    GigachatMissingCreated,
    GigachatError,
    UnreachableSlug,
    MinimaxEnvBase,
}

#[rstest]
#[case::minimax_buffered(Scenario::MinimaxBuffered)]
#[case::minimax_stream(Scenario::MinimaxStream)]
#[case::minimax_own_key(Scenario::MinimaxOwnKey)]
#[case::minimax_thinking(Scenario::MinimaxThinking)]
#[case::gigachat_buffered(Scenario::GigachatBuffered)]
#[case::gigachat_stream(Scenario::GigachatStream)]
#[case::gigachat_image_reuse(Scenario::GigachatImageReuse)]
#[case::gigachat_image_key(Scenario::GigachatImageKey)]
#[case::gigachat_seed(Scenario::GigachatSeed)]
#[case::gigachat_drop_temperature(Scenario::GigachatDropTemperature)]
#[case::gigachat_missing_created(Scenario::GigachatMissingCreated)]
#[case::gigachat_error(Scenario::GigachatError)]
#[case::unreachable_slug(Scenario::UnreachableSlug)]
#[case::minimax_env_base(Scenario::MinimaxEnvBase)]
#[tokio::test]
async fn regional_route_cases(#[case] scenario: Scenario) {
    match scenario {
        Scenario::MinimaxBuffered => test_minimax_buffered().await,
        Scenario::MinimaxStream => test_minimax_stream().await,
        Scenario::MinimaxOwnKey => test_minimax_own_key().await,
        Scenario::MinimaxThinking => test_minimax_thinking().await,
        Scenario::GigachatBuffered => test_gigachat_buffered().await,
        Scenario::GigachatStream => test_gigachat_stream().await,
        Scenario::GigachatImageReuse => test_gigachat_image_reuse().await,
        Scenario::GigachatImageKey => test_gigachat_image_uses_the_deployment_key().await,
        Scenario::GigachatSeed => test_gigachat_seed_refused().await,
        Scenario::GigachatDropTemperature => test_gigachat_temperature_dropped().await,
        Scenario::GigachatMissingCreated => test_gigachat_stamps_a_missing_created().await,
        Scenario::GigachatError => test_gigachat_error_status().await,
        Scenario::UnreachableSlug => test_unreachable_slug().await,
        Scenario::MinimaxEnvBase => test_minimax_env_base().await,
    }
}

// transform_response reads both token counts, so a reply without them is the provider's own error
const NLP_CLOUD_REPLY: &str =
    r#"{"generated_text":"hello over nlp cloud","nb_input_tokens":3,"nb_generated_tokens":2}"#;
// Two generated_text pieces, each closed by the NUL separator LiteLLM's cleaner splits on.
const NLP_CLOUD_STREAM: &str =
    "{\"generated_text\":\"hello\"}\u{0}{\"generated_text\":\" world\"}\u{0}";
const OPENAI_REPLY: &str = r#"{"id":"chat-1","object":"chat.completion","created":1700000000,"model":"qwen-max","choices":[{"index":0,"message":{"role":"assistant","content":"hello over dashscope"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

async fn test_nlp_cloud_buffered() {
    let environment = BTreeMap::new();
    let answered = exchange(
        Call {
            model: "nlp_cloud/chatdolphin",
            suffix: "/",
            extra: ", api_key: route-key",
            environment: &environment,
            request: CHAT,
        },
        reply(NLP_CLOUD_REPLY),
    )
    .await;
    assert_buffered_reply(&answered, "hello over nlp cloud");
    // the handler builds its reply without the response headers, so LiteLLM forwards none of them
    assert_eq!(header(&answered.headers, "llm_provider-content-type"), None);
    assert_eq!(header(&answered.headers, "llm_provider-x-request-id"), None);
    // the handler records no provider-call duration, so LiteLLM omits the overhead header the shared route stamps
    assert!(header(&answered.headers, "x-litellm-response-duration-ms").is_some());
    assert!(header(&answered.headers, "x-litellm-overhead-duration-ms").is_some());
    assert_sent(
        &answered,
        "POST /chatdolphin/generation",
        &["authorization: Token route-key", "\"stream\":false"],
    );
}

async fn test_nlp_cloud_stream() {
    let environment = BTreeMap::new();
    let answered = exchange(
        Call {
            model: "nlp_cloud/finetuned-llama-3-70b",
            suffix: "/",
            extra: ", api_key: route-key",
            environment: &environment,
            request: STREAM_CHAT,
        },
        stream_reply(NLP_CLOUD_STREAM),
    )
    .await;
    assert_stream_reply(&answered, &["hello", " world"]);
    assert_sent(
        &answered,
        "POST /finetuned-llama-3-70b/generation",
        &["\"stream\":true"],
    );
}

async fn test_dashscope_key_order() {
    let environment = BTreeMap::from([
        ("DASHSCOPE_API_KEY".to_owned(), "ds-key".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "openai-key".to_owned()),
    ]);
    let answered = exchange(
        Call {
            model: "dashscope/qwen-max",
            suffix: "",
            extra: "",
            environment: &environment,
            request: CHAT,
        },
        reply(OPENAI_REPLY),
    )
    .await;
    assert_buffered_reply(&answered, "hello over dashscope");
    assert_sent(
        &answered,
        "POST /chat/completions",
        &["authorization: Bearer ds-key", "\"model\":\"qwen-max\""],
    );
    assert!(!answered.sent.contains("openai-key"), "{}", answered.sent);
}

async fn test_volcengine_no_openai_key() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let environment = BTreeMap::from([
        ("VOLCENGINE_API_BASE".to_owned(), base),
        ("OPENAI_API_KEY".to_owned(), "openai-key".to_owned()),
        ("OPENAI_ORGANIZATION".to_owned(), "org-1".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list:\n  - {model_name: g, litellm_params: {model: volcengine/doubao-pro-32k, timeout: 30}, model_info: {id: dep-regional}}\n")
    .unwrap();
    let router = booted(&config, &environment);
    let built = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(CHAT.to_owned()))
        .unwrap();
    let upstream = Box::pin(provider(listener, reply(OPENAI_REPLY)));
    let (sent, answered) = tokio::join!(upstream, Box::pin(router.oneshot(built)));
    let response = answered.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert!(sent.starts_with("POST /chat/completions"), "{sent}");
    assert!(!sent.contains("openai-key"), "{sent}");
    assert!(!sent.contains("org-1"), "{sent}");
    assert!(!sent.to_lowercase().contains("authorization:"), "{sent}");
}

#[derive(Clone, Copy)]
enum CompatibleScenario {
    NlpCloudBuffered,
    NlpCloudStream,
    DashscopeKeyOrder,
    VolcengineNoOpenAiKey,
}

#[rstest]
#[case::nlp_cloud_buffered(CompatibleScenario::NlpCloudBuffered)]
#[case::nlp_cloud_stream(CompatibleScenario::NlpCloudStream)]
#[case::dashscope_key_order(CompatibleScenario::DashscopeKeyOrder)]
#[case::volcengine_no_openai_key(CompatibleScenario::VolcengineNoOpenAiKey)]
#[tokio::test]
async fn compatible_route_cases(#[case] scenario: CompatibleScenario) {
    match scenario {
        CompatibleScenario::NlpCloudBuffered => test_nlp_cloud_buffered().await,
        CompatibleScenario::NlpCloudStream => test_nlp_cloud_stream().await,
        CompatibleScenario::DashscopeKeyOrder => test_dashscope_key_order().await,
        CompatibleScenario::VolcengineNoOpenAiKey => test_volcengine_no_openai_key().await,
    }
}
