#![cfg(test)]

use crate::setup_wizard::runtime::{ExecLauncher, SystemRandom, probe::NativeCheck};
use crate::setup_wizard::{KeyCheck as _, Launcher as _, MasterKeySource as _};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use rstest::rstest;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::future::{Ready, ready};
#[cfg(unix)]
use std::io::ErrorKind;
#[cfg(unix)]
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::{net::TcpListener, runtime::Builder, task::JoinSet};

#[derive(Clone)]
struct Mock {
    status: StatusCode,
    seen: Arc<Mutex<Vec<(HeaderMap, Bytes)>>>,
    reply: &'static str,
}
fn reply(
    State(mock): State<Mock>,
    headers: HeaderMap,
    body: Bytes,
) -> Ready<(StatusCode, &'static str)> {
    mock.seen.lock().unwrap().push((headers, body));
    ready((mock.status, mock.reply))
}
#[derive(Deserialize)]
struct ChatBody {
    model: String,
    messages: Vec<Message>,
    max_tokens: u32,
}
#[derive(Deserialize)]
struct Message {
    role: String,
    content: String,
}
const OPENAI_REPLY: &str = r#"{"id":"chatcmpl-test","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
#[rstest]
#[case::success(StatusCode::OK, OPENAI_REPLY, true)]
#[case::unauthorized(StatusCode::UNAUTHORIZED, "{}", false)]
#[case::server_error(StatusCode::INTERNAL_SERVER_ERROR, "{}", false)]
#[case::malformed(StatusCode::OK, "invalid JSON", false)]
#[tokio::test]
async fn native_probe_sends_completion(
    #[case] status: StatusCode,
    #[case] response: &'static str,
    #[case] valid: bool,
) {
    let mock = Mock {
        status,
        seen: Arc::default(),
        reply: response,
    };
    assert_eq!(
        request(&mock, "OPENAI_API_BASE", "gpt-4o-mini").await,
        valid
    );
    let seen = mock.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (headers, bytes) = seen.first().unwrap();
    assert_eq!(headers.get("authorization").unwrap(), "Bearer entered-key");
    let body: ChatBody = serde_json::from_slice(bytes).unwrap();
    drop(seen);
    assert_eq!(body.model, "gpt-4o-mini");
    assert_eq!(body.max_tokens, 10);
    assert_eq!(body.messages.len(), 1);
    assert_eq!(body.messages.first().unwrap().role, "user");
    assert_eq!(
        body.messages.first().unwrap().content,
        "Hey, how's it going?"
    );
}
#[test]
fn native_probe_rejects_unknown_model() {
    let check = NativeCheck {
        environment: BTreeMap::new(),
        runtime: Builder::new_current_thread().enable_all().build().unwrap(),
    };
    assert!(!check.check("unknown", "secret"));
}
#[test]
fn real_entropy_and_failed_exec() {
    let first = SystemRandom.bytes().unwrap();
    assert_ne!(first, SystemRandom.bytes().unwrap());
    #[cfg(unix)]
    let error = ExecLauncher.exec(Path::new("/no/such/betterlite"), &["--config".to_owned()]);
    #[cfg(unix)]
    assert_eq!(error.kind(), ErrorKind::NotFound);
}

async fn request(mock: &Mock, base_env: &'static str, model: &'static str) -> bool {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route("/v1/chat/completions", post(reply))
        .route("/v1/messages", post(reply))
        .with_state(mock.clone());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut checks = JoinSet::new();
    checks.spawn_blocking(move || {
        let check = NativeCheck {
            environment: BTreeMap::from([
                (
                    base_env.to_owned(),
                    if base_env == "ANTHROPIC_API_BASE" {
                        format!("http://{address}")
                    } else {
                        format!("http://{address}/v1")
                    },
                ),
                ("OPENAI_API_KEY".to_owned(), "old-key".to_owned()),
            ]),
            runtime: Builder::new_current_thread().enable_all().build().unwrap(),
        };
        check.check(model, "entered-key")
    });
    let result = checks.join_next().await.unwrap().unwrap();
    tasks.shutdown().await;
    result
}

const ANTHROPIC_REPLY: &str = r#"{"id":"msg-test","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[{"type":"text","text":"Hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
#[tokio::test]
async fn native_anthropic_sends_completion() {
    let mock = Mock {
        status: StatusCode::OK,
        seen: Arc::default(),
        reply: ANTHROPIC_REPLY,
    };
    assert!(request(&mock, "ANTHROPIC_API_BASE", "claude-haiku-4-5-20251001").await);
    let seen = mock.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let (headers, bytes) = seen.first().unwrap();
    assert_eq!(headers.get("x-api-key").unwrap(), "entered-key");
    let body: TokenBody = serde_json::from_slice(bytes).unwrap();
    drop(seen);
    assert_eq!(body.model, "claude-haiku-4-5-20251001");
    assert_eq!(body.max_tokens, 10);
}

#[derive(Deserialize)]
struct TokenBody {
    model: String,
    max_tokens: u32,
}
