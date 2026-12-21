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
const EXPLICIT_FALSE: &str = r#"{"model":"text-model","prompt":"Once upon a time","stream":false}"#;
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
const OLLAMA_CHAT_STREAM: &str = "{\"model\":\"local-model\",\"message\":{\"role\":\"assistant\",\"content\":\"hello\"},\"done\":false}\n{\"model\":\"local-model\",\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\"}\n";

fn config(source: &str) -> Config {
    config_with_lookup(source, BTreeMap::new())
}

fn config_with_lookup(source: &str, lookup: BTreeMap<String, String>) -> Config {
    ConfigLoader { lookup }.load(source).expect("config")
}

// the chat bridge's deployment: a hosted_vllm model with its own base and the placeholder key the startup resolution stores
fn state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: hosted_vllm/local-model, api_base: '{base}', timeout: 30}}\n"
    );
    state_for(&config(&source))
}

fn openai_state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: openai/gpt-3.5-turbo-instruct, api_base: '{base}', api_key: oracle-key}}\n"
    );
    state_for(&config(&source))
}

fn experimental_openai_state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: openai/gpt-3.5-turbo-instruct, api_base: '{base}', api_key: oracle-key}}\n"
    );
    let lookup = BTreeMap::from([(
        String::from("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER"),
        String::from("true"),
    )]);
    state_for(&config_with_lookup(&source, lookup))
}

// the same deployment with general_settings.always_include_stream_usage on, which asks every stream for usage
fn included_state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: hosted_vllm/local-model, api_base: '{base}', timeout: 30}}\ngeneral_settings:\n  always_include_stream_usage: true\n"
    );
    state_for(&config(&source))
}

// the native member the text route reaches through its own ollama_chat request transform
fn ollama_state(base: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: text-model\n    litellm_params: {{model: ollama_chat/local-model, api_base: '{base}', timeout: 30}}\n"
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
    // the text arm's client named no stream, so the chat body names none and the bridge's marker never reaches the member
    assert!(!answered.sent.contains(r#""stream""#), "{}", answered.sent);
    assert!(
        !answered.sent.contains("text_completion_stream_absent"),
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

#[tokio::test]
async fn openai_chat_text_stream_uses_the_sdk_accept_header() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = openai_state(&format!("http://{address}/v1"));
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
            .to_lowercase()
            .contains("accept: application/json"),
        "{}",
        answered.sent
    );
    assert!(
        answered.sent.contains(r#""stream":true"#),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains("text_completion_stream_absent"),
        "{}",
        answered.sent
    );
}

#[tokio::test]
async fn openai_experimental_text_completion_omits_default_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = experimental_openai_state(&format!("http://{address}/v1"));
    let answered = answered(state, listener, "/v1/completions", BUFFERED, (200, REPLY)).await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered.sent.starts_with("POST /v1/chat/completions"),
        "{}",
        answered.sent
    );
    assert!(!answered.sent.contains(r#""stream""#), "{}", answered.sent);
    assert!(
        !answered.sent.contains("text_completion_stream_absent"),
        "{}",
        answered.sent
    );
}

// The text arm keeps a client's explicit false, so the member's chat body names stream false.
async fn text_buffered_explicit_false() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = state(&format!("http://{address}/v1"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        EXPLICIT_FALSE,
        (200, REPLY),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered.sent.contains(r#""stream":false"#),
        "{}",
        answered.sent
    );
}

// One text-stream case: the request and upstream reply it uses, whether general_settings.always_include_stream_usage is on, the stream_options the member must receive and whether the usage chunk reaches the caller.
struct StreamInputs {
    request: &'static str,
    reply: &'static str,
    always_include: bool,
    options: &'static str,
    usage: bool,
}

const KEEPS_CHOICE: StreamInputs = StreamInputs {
    request: STREAMED_WITH_CHOSEN_USAGE,
    reply: CHAT_USAGE_STREAM,
    always_include: false,
    options: r#""stream_options":{"include_usage":false}"#,
    usage: false,
};

const ASKS_FOR_USAGE: StreamInputs = StreamInputs {
    request: STREAMED_WITH_USAGE,
    reply: CHAT_USAGE_STREAM,
    always_include: false,
    options: r#""stream_options":{"include_usage":true}"#,
    usage: true,
};

const ALWAYS_INCLUDES: StreamInputs = StreamInputs {
    request: STREAMED,
    reply: CHAT_STREAM,
    always_include: true,
    options: r#""stream_options":{"include_usage":true}"#,
    usage: false,
};

const EMPTY_OPTIONS_TAKE_USAGE: StreamInputs = StreamInputs {
    request: STREAMED_WITH_EMPTY_OPTIONS,
    reply: CHAT_STREAM,
    always_include: true,
    options: r#""stream_options":{"include_usage":true}"#,
    usage: false,
};

const ALWAYS_KEEPS_FALSE: StreamInputs = StreamInputs {
    request: STREAMED_WITH_CHOSEN_USAGE,
    reply: CHAT_STREAM,
    always_include: true,
    options: r#""stream_options":{"include_usage":false}"#,
    usage: false,
};

// A text stream keeps the caller's usage choice, the setting fills an absent one, and the route's own marker never reaches the member.
async fn text_stream(given: StreamInputs) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let base = format!("http://{address}/v1");
    let state = if given.always_include {
        included_state(&base)
    } else {
        state(&base)
    };
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        given.request,
        (200, given.reply),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(answered.sent.contains(r#""stream":true"#), "no stream key");
    assert!(answered.sent.contains(given.options), "{}", answered.sent);
    assert_eq!(
        answered.sent.contains(r#""include_usage":true"#),
        given.options.contains("true"),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains("text_completion_route"),
        "{}",
        answered.sent
    );
    assert_eq!(
        answered.raw.contains(r#""total_tokens":5"#),
        given.usage,
        "{}",
        answered.raw
    );
}

// The native member's text stream: Ollama's NDJSON read as chunks and written back as the route's event stream.
async fn ollama_chat_text_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = ollama_state(&format!("http://{address}"));
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        STREAMED,
        (200, OLLAMA_CHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status.as_u16(), 200);
    assert!(
        answered.sent.starts_with("POST /api/chat "),
        "{}",
        answered.sent
    );
    assert!(
        answered.sent.contains(r#""stream":true"#),
        "{}",
        answered.sent
    );
    // the chat body is the member's own, so the bridge's route marker and the caller's usage options never reach it
    assert!(
        !answered.sent.contains("text_completion_route"),
        "{}",
        answered.sent
    );
    assert!(
        !answered.sent.contains("stream_options"),
        "{}",
        answered.sent
    );
    assert!(answered.raw.contains("hello"), "{}", answered.raw);
    assert!(
        answered.raw.ends_with("data: [DONE]\n\n"),
        "{}",
        answered.raw
    );
}

#[derive(Clone, Copy)]
enum Scenario {
    Buffered,
    BufferedExplicitFalse,
    TextStreamKeepsUsage,
    TextStreamAlwaysIncludesUsage,
    TextStreamEmptyOptions,
    TextStreamAlwaysIncludesUsageKeepsFalse,
    TextStreamKeepsUsageWhenAsked,
    OllamaChatTextStream,
}

#[rstest]
#[case::hosted_vllm_buffered(Scenario::Buffered)]
#[case::hosted_vllm_buffered_explicit_false(Scenario::BufferedExplicitFalse)]
#[case::hosted_vllm_text_stream_keeps_usage(Scenario::TextStreamKeepsUsage)]
#[case::hosted_vllm_text_stream_always_includes_usage(Scenario::TextStreamAlwaysIncludesUsage)]
#[case::hosted_vllm_text_stream_empty_options(Scenario::TextStreamEmptyOptions)]
#[case::hosted_vllm_text_stream_always_includes_usage_keeps_an_explicit_false(
    Scenario::TextStreamAlwaysIncludesUsageKeepsFalse
)]
#[case::hosted_vllm_text_stream_keeps_usage_when_asked(Scenario::TextStreamKeepsUsageWhenAsked)]
#[case::ollama_chat_text_stream(Scenario::OllamaChatTextStream)]
#[tokio::test]
async fn self_hosted_text_cases(#[case] scenario: Scenario) {
    match scenario {
        Scenario::Buffered => {
            hosted_vllm_buffered().await;
        }
        Scenario::BufferedExplicitFalse => {
            text_buffered_explicit_false().await;
        }
        Scenario::TextStreamKeepsUsage => {
            text_stream(KEEPS_CHOICE).await;
        }
        Scenario::TextStreamAlwaysIncludesUsage => {
            text_stream(ALWAYS_INCLUDES).await;
        }
        Scenario::TextStreamEmptyOptions => {
            text_stream(EMPTY_OPTIONS_TAKE_USAGE).await;
        }
        Scenario::TextStreamAlwaysIncludesUsageKeepsFalse => {
            text_stream(ALWAYS_KEEPS_FALSE).await;
        }
        Scenario::TextStreamKeepsUsageWhenAsked => {
            text_stream(ASKS_FOR_USAGE).await;
        }
        Scenario::OllamaChatTextStream => {
            ollama_chat_text_stream().await;
        }
    }
}
