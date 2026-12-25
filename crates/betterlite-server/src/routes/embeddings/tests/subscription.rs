use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_config::loader::ConfigLoader;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::azure_dispatch::call::Composition;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::super::embedding_routes;

const SOURCE: &str = "model_list:\n  - model_name: embed-model\n    litellm_params: {model: github_copilot/text-embedding-3-small, timeout: 30}\n";
const EMBED: &str = r#"{"model":"embed-model","input":"hello"}"#;
const REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.25],"index":0}],"model":"text-embedding-3-small","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

#[derive(Deserialize)]
struct EmbeddingReply {
    object: String,
    model: String,
    data: Vec<EmbeddingRecord>,
}

#[derive(Deserialize)]
struct EmbeddingRecord {
    embedding: Vec<f64>,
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

fn embedding_router(executor: &Arc<ChatExecutor>, state: &ServerState) -> Router {
    embedding_routes(
        Arc::clone(executor),
        None,
        None,
        Runtimes {
            anthropic: None,
            regional: None,
            self_hosted: None,
            subscription: Some(&state.subscription_runtime),
            azure: &Arc::new(Composition::default()),
            logging: None,
            legacy: None,
            system_messages_first: false,
        },
    )
}

async fn upstream(listener: TcpListener) -> String {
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
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{REPLY}",
        REPLY.len()
    );
    let _written = stream.write_all(answer.as_bytes()).await;
    String::from_utf8(received).unwrap_or_default()
}

fn embedding_app(root: &Path) -> Router {
    let environment = token_environment(root);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(SOURCE)
    .expect("config");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(5)).expect("executor");
    let shared_state = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .expect("shared");
    let shared_executor = Arc::new(executor);
    let state = ServerState::new(
        &config,
        Arc::clone(&shared_executor),
        Arc::new(shared_state),
    );
    embedding_router(&shared_executor, &state)
}

#[tokio::test]
async fn subscription_embedding_reaches_the_state_runtime() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let root = tempfile::tempdir().expect("a temp dir");
    copilot_key(root.path(), "copilot-key", &base);
    let router = embedding_app(root.path());
    let built = Request::post("/v1/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(EMBED.to_owned()))
        .expect("request");
    let (sent, answered) = tokio::join!(upstream(listener), router.oneshot(built));
    let response = answered.expect("response");
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body")
        .to_vec();
    assert_eq!(status, 200, "{sent}");
    let lowered = sent.to_lowercase();
    assert!(sent.starts_with("POST /embeddings HTTP/1.1"), "{sent}");
    assert!(
        lowered.contains("authorization: bearer copilot-key"),
        "{sent}"
    );
    assert!(
        sent.contains(r#""model":"text-embedding-3-small""#),
        "{sent}"
    );
    let reply: EmbeddingReply = serde_json::from_slice(&body).expect("reply");
    assert_eq!(reply.object, "list");
    // common_request_processing._override_openai_response_model answers the model the client named
    assert_eq!(reply.model, "embed-model");
    assert_eq!(reply.data[0].embedding, vec![0.25_f64]);
}
