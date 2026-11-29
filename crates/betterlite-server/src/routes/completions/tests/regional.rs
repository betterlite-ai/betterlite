use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::answered;

const BUFFERED: &str = r#"{"model":"chat-model","prompt":"Once upon a time"}"#;
const STREAMED: &str = r#"{"model":"chat-model","prompt":"Once upon a time","stream":true}"#;
const MINIMAX_REPLY: &str = r#"{"id":"chat-minimax","object":"chat.completion","created":1700000000,"model":"MiniMax-M2","choices":[{"index":0,"message":{"role":"assistant","content":"hello over minimax"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const GIGACHAT_STREAM: &str = concat!(
    r#"data: {"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}],"created":1700000000,"model":"GigaChat-2"}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"created":1700000000,"model":"GigaChat-2","usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

#[derive(Deserialize)]
struct TextReply {
    object: String,
    model: String,
    choices: Vec<TextChoice>,
}

#[derive(Deserialize)]
struct TextChoice {
    text: Option<String>,
}

fn regional_state(source: &str, environment: &BTreeMap<String, String>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .expect("config");
    let executor = chat_executor(&config, environment, StdRng::seed_from_u64(3)).expect("executor");
    let state_shared = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
        )
        .expect("shared"),
    );
    Arc::new(ServerState::new(&config, Arc::new(executor), state_shared))
}

// A MiniMax deployment answers a buffered text completion through the chat endpoint and the text conversion.
async fn minimax_buffered() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - {{model_name: chat-model, litellm_params: {{model: minimax/MiniMax-M2, api_base: 'http://{address}/v1', api_key: oracle-key, timeout: 30}}}}\n"
    );
    let state = regional_state(&source, &BTreeMap::new());
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        BUFFERED,
        (200, MINIMAX_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK);
    let reply: TextReply = serde_json::from_str(&answered.raw).expect("text answer");
    assert_eq!(reply.object, "text_completion");
    assert_eq!(reply.model, "chat-model");
    assert_eq!(
        reply
            .choices
            .first()
            .and_then(|choice| choice.text.as_deref()),
        Some("hello over minimax")
    );
    assert!(
        answered.sent.starts_with("POST /v1/chat/completions"),
        "{}",
        answered.sent
    );
    assert!(
        answered.sent.contains("authorization: Bearer oracle-key"),
        "{}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"model\":\"MiniMax-M2\""),
        "{}",
        answered.sent
    );
}

// A GigaChat deployment answers a streamed text completion through its own frames.
async fn gigachat_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let environment = BTreeMap::from([(
        String::from("GIGACHAT_ACCESS_TOKEN"),
        String::from("route-token"),
    )]);
    let source = format!(
        "model_list:\n  - {{model_name: chat-model, litellm_params: {{model: gigachat/GigaChat-2, api_base: 'http://{address}/api/v1', timeout: 30}}}}\n"
    );
    let state = regional_state(&source, &environment);
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED,
        (200, GIGACHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK);
    assert!(
        answered.raw.ends_with("data: [DONE]\n\n"),
        "{:?}",
        answered.raw
    );
    assert!(answered.raw.contains("hello"), "{}", answered.raw);
    assert!(
        answered.sent.starts_with("POST /api/v1/chat/completions"),
        "{}",
        answered.sent
    );
    assert!(
        answered.sent.contains("authorization: Bearer route-token"),
        "{}",
        answered.sent
    );
}

#[derive(Clone, Copy)]
enum Scenario {
    MinimaxBuffered,
    GigachatStream,
}

#[rstest]
#[case::minimax_buffered(Scenario::MinimaxBuffered)]
#[case::gigachat_stream(Scenario::GigachatStream)]
#[tokio::test]
async fn regional_text_cases(#[case] scenario: Scenario) {
    match scenario {
        Scenario::MinimaxBuffered => minimax_buffered().await,
        Scenario::GigachatStream => gigachat_stream().await,
    }
}
