use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::answered;

const BUFFERED: &str = r#"{"model":"chat-model","prompt":"Once upon a time"}"#;
const BUFFERED_NAMED_NOT_STREAMED: &str =
    r#"{"model":"chat-model","prompt":"Once upon a time","stream":false}"#;
const STREAMED: &str = r#"{"model":"chat-model","prompt":"Once upon a time","stream":true}"#;
const MINIMAX_REPLY: &str = r#"{"id":"chat-minimax","object":"chat.completion","created":1700000000,"model":"MiniMax-M2","choices":[{"index":0,"message":{"role":"assistant","content":"hello over minimax"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const NLP_CLOUD_REPLY: &str =
    r#"{"generated_text":"hello over nlp cloud","nb_input_tokens":3,"nb_generated_tokens":2}"#;
const GIGACHAT_STREAM: &str = concat!(
    r#"data: {"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}],"created":1700000000,"model":"GigaChat-2"}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"created":1700000000,"model":"GigaChat-2","usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);
const STREAMED_WITH_USAGE: &str = r#"{"model":"chat-model","prompt":"Once upon a time","stream":true,"stream_options":{"include_usage":true}}"#;
const MINIMAX_STREAM: &str = concat!(
    r#"data: {"id":"chat-minimax","object":"chat.completion.chunk","created":1700000000,"model":"MiniMax-M2","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chat-minimax","object":"chat.completion.chunk","created":1700000000,"model":"MiniMax-M2","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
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
    let mut state_shared = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("shared");
    state_shared.live_secrets.environment = Arc::new(AsyncMutex::new(environment.clone()));
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(state_shared),
    ))
}

// The request the provider received: its start line and every needle the call should carry.
fn assert_sent(sent: &str, start: &str, needles: &[&str]) {
    assert!(sent.starts_with(start), "{sent}");
    for needle in needles {
        assert!(sent.contains(*needle), "{sent}");
    }
}

// The request a MiniMax text completion through the booted route sent its provider.
async fn minimax_text(request: &'static str) -> String {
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
        request,
        (200, MINIMAX_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK);
    let reply: TextReply = serde_json::from_str(&answered.raw).expect("text answer");
    assert_eq!(reply.object, "text_completion");
    assert_eq!(reply.model, "chat-model");
    let text = reply
        .choices
        .first()
        .and_then(|choice| choice.text.as_deref());
    assert_eq!(text, Some("hello over minimax"));
    answered.sent
}

// A MiniMax deployment answers a buffered text completion through the chat endpoint and the text conversion.
async fn minimax_buffered() {
    let sent = minimax_text(BUFFERED).await;
    assert_sent(
        &sent,
        "POST /v1/chat/completions",
        &[
            "authorization: Bearer oracle-key",
            "\"model\":\"MiniMax-M2\"",
        ],
    );
    // the text route named no stream, so the provider body carries none
    assert!(!sent.contains("\"stream\":"), "{sent}");
}

// A text client's own stream:false is a parameter the provider body carries, the way LiteLLM's text arm sends it.
async fn minimax_named_not_streamed() {
    let sent = minimax_text(BUFFERED_NAMED_NOT_STREAMED).await;
    assert!(sent.contains("\"stream\":false"), "{sent}");
}

// LiteLLM's text arm gives the NLP Cloud handler no stream, so its provider body carries no stream key.
async fn nlp_cloud_buffered() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - {{model_name: chat-model, litellm_params: {{model: nlp_cloud/chatdolphin, api_base: 'http://{address}/', api_key: oracle-key, timeout: 30}}}}\n"
    );
    let state = regional_state(&source, &BTreeMap::new());
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        BUFFERED,
        (200, NLP_CLOUD_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK);
    let reply: TextReply = serde_json::from_str(&answered.raw).expect("text answer");
    assert_eq!(reply.object, "text_completion");
    assert_eq!(reply.model, "chat-model");
    let text = reply
        .choices
        .first()
        .and_then(|choice| choice.text.as_deref());
    assert_eq!(text, Some("hello over nlp cloud"));
    assert_sent(
        &answered.sent,
        "POST /chatdolphin/generation",
        &["authorization: Token oracle-key"],
    );
    // the text route named no stream, so the provider body carries none
    assert!(!answered.sent.contains("\"stream\":"), "{}", answered.sent);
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
    assert_sent(
        &answered.sent,
        "POST /api/v1/chat/completions",
        &["authorization: Bearer route-token"],
    );
}

// A MiniMax stream answers the client's usage choice, keeping the compatible arm's closing usage chunk.
#[tokio::test]
async fn minimax_stream_keeps_the_usage_chunk_the_client_asks_for() {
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
        STREAMED_WITH_USAGE,
        (200, MINIMAX_STREAM),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK);
    assert!(
        answered.raw.contains(r#""total_tokens":5"#),
        "{}",
        answered.raw
    );
    assert!(
        answered.raw.ends_with("data: [DONE]\n\n"),
        "{:?}",
        answered.raw
    );
}

#[derive(Clone, Copy)]
enum Scenario {
    MinimaxBuffered,
    MinimaxNamedNotStreamed,
    NlpCloudBuffered,
    GigachatStream,
}

#[rstest]
#[case::minimax_buffered(Scenario::MinimaxBuffered)]
#[case::minimax_named_not_streamed(Scenario::MinimaxNamedNotStreamed)]
#[case::nlp_cloud_buffered(Scenario::NlpCloudBuffered)]
#[case::gigachat_stream(Scenario::GigachatStream)]
#[tokio::test]
async fn regional_text_cases(#[case] scenario: Scenario) {
    match scenario {
        Scenario::MinimaxBuffered => minimax_buffered().await,
        Scenario::MinimaxNamedNotStreamed => minimax_named_not_streamed().await,
        Scenario::NlpCloudBuffered => nlp_cloud_buffered().await,
        Scenario::GigachatStream => gigachat_stream().await,
    }
}
