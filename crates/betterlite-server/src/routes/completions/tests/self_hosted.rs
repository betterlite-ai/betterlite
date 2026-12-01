use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rstest::rstest;
use tokio::net::TcpListener;

use crate::routes::tests::state_for;
use crate::state::ServerState;

use super::answered;

const BUFFERED: &str = r#"{"model":"text-model","prompt":"Once upon a time"}"#;
const REPLY: &str = r#"{"id":"chatcmpl-route","object":"chat.completion","created":7,"model":"local-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello over the local server"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config")
}

// the chat bridge's deployment: a hosted_vllm model with its own base and the placeholder key the startup resolution stores
fn state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: hosted_vllm/local-model, api_base: '{base}', timeout: 30}}\n"
    );
    state_for(&config(&source))
}

async fn hosted_vllm_buffered() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = state(&format!("http://{address}/v1"));
    let answered = answered(state, listener, "/v1/completions", BUFFERED, (200, REPLY)).await;
    assert_eq!(answered.status.as_u16(), 200);
    assert_eq!(answered.body.object.as_deref(), Some("text_completion"));
    assert_eq!(answered.body.model.as_deref(), Some("text-model"));
    assert_eq!(
        answered
            .body
            .choices
            .first()
            .and_then(|choice| choice.text.as_deref()),
        Some("hello over the local server")
    );
    assert!(
        answered.sent.starts_with("POST /v1/chat/completions"),
        "{}",
        answered.sent
    );
    assert!(
        answered
            .sent
            .to_lowercase()
            .contains("authorization: bearer fake-api-key"),
        "{}",
        answered.sent
    );
}

#[derive(Clone, Copy)]
enum Scenario {
    HostedVllmBuffered,
}

#[rstest]
#[case::hosted_vllm_buffered(Scenario::HostedVllmBuffered)]
#[tokio::test]
async fn self_hosted_text_cases(#[case] scenario: Scenario) {
    match scenario {
        Scenario::HostedVllmBuffered => hosted_vllm_buffered().await,
    }
}
