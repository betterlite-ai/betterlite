use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rstest::rstest;
use tokio::net::TcpListener;

use crate::routes::tests::state_for;
use crate::state::ServerState;

use super::{CHAT_STREAM, answered};

const BUFFERED: &str = r#"{"model":"text-model","prompt":"Once upon a time"}"#;
const STREAMED: &str = r#"{"model":"text-model","prompt":"Once upon a time","stream":true}"#;
const STREAMED_WITH_CHOSEN_USAGE: &str = r#"{"model":"text-model","prompt":"Once upon a time","stream":true,"stream_options":{"include_usage":false}}"#;
const STREAMED_WITH_EMPTY_OPTIONS: &str =
    r#"{"model":"text-model","prompt":"Once upon a time","stream":true,"stream_options":{}}"#;
const STREAMED_WITH_USAGE: &str = r#"{"model":"text-model","prompt":"Once upon a time","stream":true,"stream_options":{"include_usage":true}}"#;
const CHAT_USAGE_STREAM: &str = concat!(
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"local-model","choices":[{"index":0,"delta":{"role":"assistant","content":" hello"},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"local-model","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);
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

// the same deployment with general_settings.always_include_stream_usage on, which asks every stream for usage
fn included_state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: hosted_vllm/local-model, api_base: '{base}', timeout: 30}}\ngeneral_settings:\n  always_include_stream_usage: true\n"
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

// A /v1/completions stream keeps the caller's include_usage false, where the chat route would ask for usage.
async fn hosted_vllm_text_stream_keeps_the_usage_choice() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = state(&format!("http://{address}/v1"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED_WITH_CHOSEN_USAGE,
        (200, CHAT_USAGE_STREAM),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered
            .sent
            .contains(r#""stream_options":{"include_usage":false}"#),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains(r#""include_usage":true"#),
        "{}",
        answered.sent
    );
    // the client asked for no usage, so the provider's closing usage chunk never reaches it
    assert!(
        !answered.raw.contains(r#""total_tokens":5"#),
        "{}",
        answered.raw
    );
    // the bridge's own route marker is not a provider parameter
    assert!(
        !answered.sent.contains("text_completion_route"),
        "{}",
        answered.sent
    );
}

// A text caller's include_usage true keeps the provider's closing usage chunk in the route's answer.
async fn hosted_vllm_text_stream_keeps_the_usage_when_asked() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = state(&format!("http://{address}/v1"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED_WITH_USAGE,
        (200, CHAT_USAGE_STREAM),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered.raw.contains(r#""total_tokens":5"#),
        "{}",
        answered.raw
    );
}

// With always_include_stream_usage on, the text route asks for usage too, and the route keeps the options the provider got.
async fn hosted_vllm_text_stream_includes_usage_when_configured() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = included_state(&format!("http://{address}/v1"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED,
        (200, CHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered
            .sent
            .contains(r#""stream_options":{"include_usage":true}"#),
        "{}",
        answered.sent
    );
}

// An empty options object names no include_usage, so with always_include_stream_usage on the route fills it in.
async fn hosted_vllm_text_stream_empty_options_take_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = included_state(&format!("http://{address}/v1"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED_WITH_EMPTY_OPTIONS,
        (200, CHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered
            .sent
            .contains(r#""stream_options":{"include_usage":true}"#),
        "{}",
        answered.sent
    );
}

// The setting asks for usage only where the caller named none, so an explicit false keeps the text stream quiet.
async fn hosted_vllm_text_stream_always_includes_usage_keeps_an_explicit_false() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = included_state(&format!("http://{address}/v1"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED_WITH_CHOSEN_USAGE,
        (200, CHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered
            .sent
            .contains(r#""stream_options":{"include_usage":false}"#),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains(r#""include_usage":true"#),
        "{}",
        answered.sent
    );
}

#[derive(Clone, Copy)]
enum Scenario {
    HostedVllmBuffered,
    HostedVllmTextStreamKeepsUsage,
    HostedVllmTextStreamAlwaysIncludesUsage,
    HostedVllmTextStreamEmptyOptions,
    HostedVllmTextStreamAlwaysIncludesUsageKeepsFalse,
    HostedVllmTextStreamKeepsUsageWhenAsked,
}

#[rstest]
#[case::hosted_vllm_buffered(Scenario::HostedVllmBuffered)]
#[case::hosted_vllm_text_stream_keeps_usage(Scenario::HostedVllmTextStreamKeepsUsage)]
#[case::hosted_vllm_text_stream_always_includes_usage(
    Scenario::HostedVllmTextStreamAlwaysIncludesUsage
)]
#[case::hosted_vllm_text_stream_empty_options(Scenario::HostedVllmTextStreamEmptyOptions)]
#[case::hosted_vllm_text_stream_always_includes_usage_keeps_an_explicit_false(
    Scenario::HostedVllmTextStreamAlwaysIncludesUsageKeepsFalse
)]
#[case::hosted_vllm_text_stream_keeps_usage_when_asked(
    Scenario::HostedVllmTextStreamKeepsUsageWhenAsked
)]
#[tokio::test]
async fn self_hosted_text_cases(#[case] scenario: Scenario) {
    match scenario {
        Scenario::HostedVllmBuffered => hosted_vllm_buffered().await,
        Scenario::HostedVllmTextStreamKeepsUsage => {
            hosted_vllm_text_stream_keeps_the_usage_choice().await;
        }
        Scenario::HostedVllmTextStreamAlwaysIncludesUsage => {
            hosted_vllm_text_stream_includes_usage_when_configured().await;
        }
        Scenario::HostedVllmTextStreamEmptyOptions => {
            hosted_vllm_text_stream_empty_options_take_usage().await;
        }
        Scenario::HostedVllmTextStreamAlwaysIncludesUsageKeepsFalse => {
            hosted_vllm_text_stream_always_includes_usage_keeps_an_explicit_false().await;
        }
        Scenario::HostedVllmTextStreamKeepsUsageWhenAsked => {
            hosted_vllm_text_stream_keeps_the_usage_when_asked().await;
        }
    }
}
