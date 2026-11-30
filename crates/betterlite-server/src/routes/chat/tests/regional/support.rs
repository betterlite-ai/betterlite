use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::routes::chat::chat_routes_with_call_id;
use crate::server::chat_setup::chat_executor;

use super::super::{Exchange, header};
use super::{CHAT, GIGACHAT_REPLY};

pub(super) struct Answer<'body> {
    pub(super) status: u16,
    pub(super) headers: &'static str,
    pub(super) body: &'body str,
}

#[derive(Deserialize)]
pub(super) struct Reply {
    object: String,
    model: String,
    pub(super) created: i64,
    choices: Vec<ReplyChoice>,
}

#[derive(Deserialize)]
pub(super) struct ErrorReply {
    pub(super) error: ErrorFields,
}

#[derive(Deserialize)]
pub(super) struct ErrorFields {
    pub(super) code: String,
}

#[derive(Deserialize)]
struct ReplyChoice {
    message: ReplyMessage,
}

#[derive(Deserialize)]
struct ReplyMessage {
    content: Option<String>,
}

pub(super) struct Recorded {
    path: String,
    head: String,
    body: Vec<u8>,
}

// the booted chat router over one loaded config, with the regional runtime the anthropic helper builds
pub(super) fn booted(config: &Config, environment: &BTreeMap<String, String>) -> Router {
    let executor = chat_executor(config, environment, StdRng::seed_from_u64(3)).expect("executor");
    chat_routes_with_call_id(
        Arc::new(super::super::anthropic::calls(config, executor)),
        false,
    )
    .expect("routes")
}

pub(super) fn source(api_base: &str, model: &str, extra: &str) -> String {
    format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: {model}, api_base: '{api_base}'{extra}, timeout: 30}}, model_info: {{id: dep-regional}}}}\n"
    )
}

pub(super) fn reply(body: &str) -> Answer<'_> {
    Answer {
        status: 200,
        headers: "content-type: application/json\r\nx-request-id: req-regional\r\n",
        body,
    }
}

pub(super) fn stream_reply(body: &str) -> Answer<'_> {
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

pub(super) async fn provider(listener: TcpListener, answer: Answer<'_>) -> String {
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
pub(super) struct Call<'call> {
    pub(super) model: &'call str,
    pub(super) suffix: &'call str,
    pub(super) extra: &'call str,
    pub(super) environment: &'call BTreeMap<String, String>,
    pub(super) request: &'call str,
}

pub(super) async fn exchange(call: Call<'_>, answer: Answer<'_>) -> Exchange {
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
pub(super) async fn gigachat_exchange(
    environment: &BTreeMap<String, String>,
    answer: Answer<'_>,
) -> Exchange {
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

pub(super) async fn post(router: Router, request: &str) -> (u16, Vec<u8>) {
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
pub(super) async fn gigachat_upstream(listener: TcpListener, seen: Arc<Mutex<Vec<Recorded>>>) {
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
pub(super) fn assert_buffered_reply(answered: &Exchange, content: &str) {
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
pub(super) fn assert_stream_reply(answered: &Exchange, needles: &[&str]) {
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
pub(super) fn assert_sent(answered: &Exchange, start: &str, needles: &[&str]) {
    assert!(answered.sent.starts_with(start), "{}", answered.sent);
    for needle in needles {
        assert!(answered.sent.contains(*needle), "{}", answered.sent);
    }
}

// The traffic the upstream saw: one /files upload, then two chats that both carry the id that upload returned.
pub(super) fn assert_one_upload_and_reuse(records: &[Recorded]) {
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

// The traffic the upstream saw: the OAuth call carried the deployment key, and exactly one /files upload went out.
pub(super) fn assert_deployment_key_and_one_upload(records: &[Recorded]) {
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
