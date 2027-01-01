use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::header;

const CHAT: &str = r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"temperature":0.2}"#;
const STREAM_CHAT: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const REPLY: &str = r#"{"id":"chatcmpl-route","object":"chat.completion","created":7,"model":"local-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello over the local server"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const STREAM: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"local-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
const OLLAMA_REPLY: &str = r#"{"model":"local-model","created":7,"message":{"role":"assistant","content":"hello over the local server"},"done":true,"done_reason":"stop","prompt_eval_count":3,"eval_count":2}"#;
const OLLAMA_STREAM: &str = "{\"model\":\"local-model\",\"message\":{\"role\":\"assistant\",\"content\":\"hello\"},\"done\":false}\n{\"model\":\"local-model\",\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\"}\n";
const OLLAMA_HEADERS: &str = "content-type: application/x-ndjson\r\n";
const JSON_HEADERS: &str = "content-type: application/json\r\n";
const STREAM_HEADERS: &str = "content-type: text/event-stream\r\n";

#[derive(Deserialize)]
struct Reply {
    object: String,
    model: String,
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
}

#[derive(Deserialize)]
struct Message {
    content: Option<String>,
}

fn booted(config: &Config, environment: BTreeMap<String, String>) -> (Router, Arc<ServerState>) {
    let executor = chat_executor(config, &environment, StdRng::seed_from_u64(3)).expect("executor");
    let shared_state = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment,
    )
    .expect("shared");
    let state = Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared_state),
    ));
    // startup installs the router the route answers through
    state
        .shared
        .router
        .install_from_config(config, false, RouterConstruction::default())
        .expect("the router installs");
    let calls = ChatCalls::new(config, Arc::clone(&state.executor), &state).expect("calls");
    // The proxy adds stream usage during pre-call, which the route skips without the server extension.
    let router = chat_routes_with_call_id(Arc::new(calls), false)
        .expect("routes")
        .layer(Extension(Arc::clone(&state)));
    (router, state)
}

#[derive(Clone, Copy)]
enum Scenario {
    HostedVllmBuffered,
    HostedVllmStream,
    HostedVllmUsageDisabled,
    OpenaiKeyUnused,
    XinferenceOpenaiKeyUnused,
    DockerModelRunnerDummyKey,
    OllamaChatBuffered,
    OllamaChatStream,
}

fn config_source(scenario: Scenario, base: &str) -> String {
    let mut source = match scenario {
        Scenario::HostedVllmBuffered
        | Scenario::HostedVllmStream
        | Scenario::HostedVllmUsageDisabled
        | Scenario::OpenaiKeyUnused => {
            format!(
                "model_list:\n  - {{model_name: g, litellm_params: {{model: hosted_vllm/local-model, api_base: '{base}/v1', timeout: 30}}}}\n"
            )
        }
        Scenario::XinferenceOpenaiKeyUnused => format!(
            "model_list:\n  - {{model_name: g, litellm_params: {{model: xinference/local-model, api_base: '{base}/v1', timeout: 30}}}}\n"
        ),
        Scenario::DockerModelRunnerDummyKey => String::from(
            "model_list:\n  - {model_name: g, litellm_params: {model: docker_model_runner/local-model, timeout: 30}}\n",
        ),
        Scenario::OllamaChatBuffered | Scenario::OllamaChatStream => format!(
            "model_list:\n  - {{model_name: g, litellm_params: {{model: ollama_chat/local-model, api_base: '{base}', timeout: 30}}}}\n"
        ),
    };
    if matches!(scenario, Scenario::HostedVllmUsageDisabled) {
        source.push_str("general_settings:\n  always_include_stream_usage: false\n");
    }
    source
}

fn boot_environment(scenario: Scenario, base: &str) -> BTreeMap<String, String> {
    match scenario {
        Scenario::OpenaiKeyUnused | Scenario::XinferenceOpenaiKeyUnused => BTreeMap::from([
            (
                String::from("OPENAI_API_KEY"),
                String::from("openai-env-key"),
            ),
            (String::from("OPENAI_API_BASE"), format!("{base}/openai/v1")),
            (
                String::from("OPENAI_ORGANIZATION"),
                String::from("openai-env-org"),
            ),
        ]),
        Scenario::DockerModelRunnerDummyKey => BTreeMap::from([(
            String::from("DOCKER_MODEL_RUNNER_API_BASE"),
            format!("{base}/engines/llama.cpp"),
        )]),
        Scenario::HostedVllmBuffered
        | Scenario::HostedVllmStream
        | Scenario::HostedVllmUsageDisabled
        | Scenario::OllamaChatBuffered
        | Scenario::OllamaChatStream => BTreeMap::new(),
    }
}

struct Inputs {
    request: &'static str,
    reply_headers: &'static str,
    reply_body: &'static str,
    path: &'static str,
    authorization: Option<&'static str>,
    streamed: bool,
    // the member's own request transform keeps the route's stream options, or drops them as ollama_chat does
    stream_options: bool,
}

const BUFFERED: Inputs = Inputs {
    request: CHAT,
    reply_headers: JSON_HEADERS,
    reply_body: REPLY,
    path: "/v1/chat/completions",
    authorization: Some("Bearer fake-api-key"),
    streamed: false,
    stream_options: false,
};

const STREAMED: Inputs = Inputs {
    request: STREAM_CHAT,
    reply_headers: STREAM_HEADERS,
    reply_body: STREAM,
    path: "/v1/chat/completions",
    authorization: Some("Bearer fake-api-key"),
    streamed: true,
    stream_options: true,
};

const XINFERENCE: Inputs = Inputs {
    request: CHAT,
    reply_headers: JSON_HEADERS,
    reply_body: REPLY,
    path: "/v1/chat/completions",
    authorization: None,
    streamed: false,
    stream_options: false,
};

const DOCKER_MODEL_RUNNER: Inputs = Inputs {
    request: CHAT,
    reply_headers: JSON_HEADERS,
    reply_body: REPLY,
    path: "/engines/llama.cpp/v1/chat/completions",
    authorization: Some("Bearer dummy-key"),
    streamed: false,
    stream_options: false,
};

const OLLAMA_BUFFERED: Inputs = Inputs {
    request: CHAT,
    reply_headers: OLLAMA_HEADERS,
    reply_body: OLLAMA_REPLY,
    path: "/api/chat",
    authorization: None,
    streamed: false,
    stream_options: false,
};

const OLLAMA_STREAMED: Inputs = Inputs {
    request: STREAM_CHAT,
    reply_headers: OLLAMA_HEADERS,
    reply_body: OLLAMA_STREAM,
    path: "/api/chat",
    authorization: None,
    streamed: true,
    stream_options: false,
};

const fn inputs(scenario: Scenario) -> Inputs {
    match scenario {
        Scenario::HostedVllmBuffered | Scenario::OpenaiKeyUnused => BUFFERED,
        Scenario::HostedVllmStream => STREAMED,
        Scenario::HostedVllmUsageDisabled => Inputs {
            stream_options: false,
            ..STREAMED
        },
        Scenario::XinferenceOpenaiKeyUnused => XINFERENCE,
        Scenario::DockerModelRunnerDummyKey => DOCKER_MODEL_RUNNER,
        Scenario::OllamaChatBuffered => OLLAMA_BUFFERED,
        Scenario::OllamaChatStream => OLLAMA_STREAMED,
    }
}

async fn upstream(listener: TcpListener, headers: &str, body: &str) -> String {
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
    let head = format!(
        "HTTP/1.1 200 OK\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _written = stream.write_all(head.as_bytes()).await;
    String::from_utf8(received).unwrap_or_default()
}

async fn run(scenario: Scenario) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    let source = config_source(scenario, &base);
    let environment = boot_environment(scenario, &base);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .expect("config");
    let (router, state) = booted(&config, environment);
    let given = inputs(scenario);
    let built = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(given.request.to_owned()))
        .expect("request");
    let served = upstream(listener, given.reply_headers, given.reply_body);
    let (sent, answered) = tokio::join!(served, router.oneshot(built));
    let response = answered.expect("response");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("body")
        .to_vec();
    drain_tasks(&state).await;
    assert_reply(&given, status, &headers, &sent, body);
}

fn assert_reply(given: &Inputs, status: u16, headers: &HeaderMap, sent: &str, body: Vec<u8>) {
    assert_eq!(status, 200, "{sent}");
    let lowered = sent.to_lowercase();
    assert!(sent.starts_with(&format!("POST {} ", given.path)), "{sent}");
    assert!(!lowered.contains("openai-organization"), "{sent}");
    assert!(!lowered.contains("openai-env-key"), "{sent}");
    match given.authorization {
        Some(authorization) => assert!(
            lowered.contains(&format!("authorization: {}", authorization.to_lowercase())),
            "{sent}"
        ),
        None => assert!(!lowered.contains("authorization:"), "{sent}"),
    }
    if given.streamed {
        assert_stream_reply(given, headers, sent, body);
        return;
    }
    // the chat route names its stream flag even when it is false, since the router hands completion() one
    assert!(sent.contains(r#""stream":false"#), "{sent}");
    let reply: Reply = serde_json::from_slice(&body).expect("reply");
    assert_eq!(reply.object, "chat.completion");
    assert_eq!(reply.model, "g");
    assert_eq!(
        reply.choices[0].message.content.as_deref(),
        Some("hello over the local server")
    );
}

fn assert_stream_reply(given: &Inputs, headers: &HeaderMap, sent: &str, body: Vec<u8>) {
    assert_eq!(
        header(headers, "content-type"),
        Some("text/event-stream; charset=utf-8")
    );
    let text = String::from_utf8(body).expect("stream text");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    assert!(text.contains("hello"), "{text}");
    if given.stream_options {
        assert!(
            sent.contains(r#""stream_options":{"include_usage":true}"#),
            "{sent}"
        );
    } else {
        assert!(!sent.contains("stream_options"), "{sent}");
    }
    assert!(sent.contains(r#""stream":true"#), "{sent}");
}

#[rstest]
#[case::hosted_vllm_buffered(Scenario::HostedVllmBuffered)]
#[case::hosted_vllm_stream(Scenario::HostedVllmStream)]
#[case::openai_key_unused(Scenario::OpenaiKeyUnused)]
#[case::xinference_openai_key_unused(Scenario::XinferenceOpenaiKeyUnused)]
#[case::docker_model_runner_dummy_key(Scenario::DockerModelRunnerDummyKey)]
#[case::ollama_chat_buffered(Scenario::OllamaChatBuffered)]
#[case::ollama_chat_stream(Scenario::OllamaChatStream)]
#[case::hosted_vllm_usage_disabled(Scenario::HostedVllmUsageDisabled)]
#[tokio::test]
async fn self_hosted_route_cases(#[case] scenario: Scenario) {
    run(scenario).await;
}
