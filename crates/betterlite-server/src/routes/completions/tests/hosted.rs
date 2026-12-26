use std::collections::BTreeMap;
use std::str;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use rstest::rstest;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::{AnswerBody, answered, config, serve};
use crate::routes::audio;
use crate::routes::tests::state_for;

const HOSTED_CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
const HOSTED_CHAT_REPLY: &str = r#"{"id":"chat-reply","object":"chat.completion","created":1,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const HOSTED_CHAT_STREAM_WITH_USAGE: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);
const HOSTED_TEXT_REPLY: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"upstream","choices":[{"text":"answer","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

#[rstest]
#[case::groq("groq", "groq/llama-3.1-8b-instant")]
#[case::perplexity("perplexity", "perplexity/sonar")]
#[tokio::test]
async fn bridged_text_completions(#[case] name: &str, #[case] model: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello"}"#,
        (200, HOSTED_CHAT_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert_eq!(answered.body.object.as_deref(), Some("text_completion"));
    assert_eq!(
        answered
            .body
            .choices
            .first()
            .and_then(|choice| choice.text.as_deref()),
        Some("answer"),
        "{name}"
    );
    assert!(answered.sent.contains("/chat/completions"), "{name}");
    assert!(
        !answered.sent.contains("\"stream\""),
        "{name}: {}",
        answered.sent
    );
}

#[rstest]
#[case::groq("groq", "groq/llama-3.1-8b-instant", Some(false))]
#[case::perplexity("perplexity", "perplexity/sonar", None)]
#[tokio::test]
async fn named_text_streams_keep_their_rule(
    #[case] name: &str,
    #[case] model: &str,
    #[case] named: Option<bool>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","stream":false}"#,
        (200, HOSTED_CHAT_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    match named {
        Some(value) => assert!(
            answered.sent.contains(&format!("\"stream\":{value}")),
            "{name}: {}",
            answered.sent
        ),
        None => assert!(
            !answered.sent.contains("\"stream\""),
            "{name}: {}",
            answered.sent
        ),
    }
}

#[rstest]
#[case::fireworks(
    "fireworks_ai",
    "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct",
    "\"model\":\"accounts/fireworks/models/llama-v3p1-8b-instruct\"",
    "\"response_format\":{"
)]
#[case::together(
    "together_ai",
    "together_ai/meta-llama/Llama-3.3-70B-Instruct-Turbo",
    "\"model\":\"meta-llama/Llama-3.3-70B-Instruct-Turbo\"",
    "\"guided_json\":{\"type\":\"object\"}"
)]
#[tokio::test]
async fn text_endpoint_platforms_reach_the_text_endpoint(
    #[case] name: &str,
    #[case] model: &str,
    #[case] sent_model: &str,
    #[case] guided: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","guided_json":{"type":"object"}}"#,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert_eq!(answered.body.object.as_deref(), Some("text_completion"));
    assert_eq!(
        answered
            .body
            .choices
            .first()
            .and_then(|choice| choice.text.as_deref()),
        Some("answer"),
        "{name}"
    );
    assert!(
        answered.sent.starts_with("POST /v1/completions "),
        "{name}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains(sent_model),
        "{name}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"prompt\":\"hello\""),
        "{name}: {}",
        answered.sent
    );
    // the SDK spreads extra_body into the JSON body, so the guided param or its Fireworks translation sits at the top level
    assert!(answered.sent.contains(guided), "{name}: {}", answered.sent);
    assert!(
        !answered.sent.contains("extra_body"),
        "{name}: {}",
        answered.sent
    );
}

#[rstest]
#[case::groq("groq", "groq/llama-3.1-8b-instant")]
#[case::perplexity("perplexity", "perplexity/sonar")]
#[case::nvidia_nim("nvidia_nim", "nvidia_nim/nvidia/nemotron-4-340b-instruct")]
#[case::cloudflare("cloudflare", "cloudflare/@cf/meta/llama-3.1-8b-instruct")]
#[tokio::test]
async fn hosted_text_completion_streams_use_the_gateway_runtime(
    #[case] name: &str,
    #[case] model: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([(String::from("CLOUDFLARE_ACCOUNT_ID"), String::from("acct"))]),
    }
    .load(&source)
    .expect("hosted config");
    let state = state_for(&loaded);
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","stream":true}"#,
        (200, HOSTED_CHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert!(answered.raw.contains("answer"), "{name}: {}", answered.raw);
    assert!(
        answered.sent.contains("/chat/completions"),
        "{name}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"stream\":true"),
        "{name}: {}",
        answered.sent
    );
}

#[rstest]
#[case::perplexity("perplexity", "perplexity/sonar")]
#[case::nvidia_nim("nvidia_nim", "nvidia_nim/nvidia/nemotron-4-340b-instruct")]
#[tokio::test]
async fn hosted_text_completion_streams_carry_usage_when_asked(
    #[case] name: &str,
    #[case] model: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","stream":true,"stream_options":{"include_usage":true}}"#,
        (200, HOSTED_CHAT_STREAM_WITH_USAGE),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert!(
        answered.raw.contains("\"usage\":{"),
        "{name}: {}",
        answered.raw
    );
}

// main.py's inception branch moves the OpenAI text call to the /fim base with the deployment's own key
#[rstest]
#[case::v1(
    "/v1/completions",
    r#"{"model":"hosted-fim","prompt":"def f(","suffix":"return 1"}"#
)]
#[case::streamed(
    "/completions",
    r#"{"model":"hosted-fim","prompt":"def f(","suffix":"return 1","stream":true}"#
)]
#[tokio::test]
async fn inception_fim_reaches_the_fim_endpoint(#[case] path: &str, #[case] body: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-fim\n    litellm_params: {{model: text-completion-inception/mercury-coder, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        path,
        body,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert!(
        answered.sent.starts_with("POST /v1/fim/completions "),
        "{path}: {}",
        answered.sent
    );
    assert!(
        answered
            .sent
            .to_ascii_lowercase()
            .contains("authorization: bearer oracle-key"),
        "{path}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"model\":\"mercury-coder\""),
        "{path}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"suffix\":\"return 1\""),
        "{path}: {}",
        answered.sent
    );
}

fn groq_upload(format: &str) -> Request<Body> {
    let parts = format!(
        "--sample\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nvoice\r\n\
         --sample\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nen\r\n\
         --sample\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\n{format}\r\n\
         --sample\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\nrecording\r\n--sample--\r\n"
    );
    Request::post("/v1/audio/transcriptions")
        .header("content-type", "multipart/form-data; boundary=sample")
        .body(Body::from(parts))
        .expect("multipart request")
}

fn groq_app(source: &str) -> Router {
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([
            (String::from("OPENAI_API_KEY"), String::from("openai-only")),
            (
                String::from("OPENAI_ORGANIZATION"),
                String::from("private-org"),
            ),
        ]),
    }
    .load(source)
    .expect("groq config");
    audio::routes(&state_for(&loaded))
}

#[rstest]
#[case::verbose_json("api_key: deployment-key", false, "verbose_json", "deployment-key")]
#[case::global_drop("drop_params: false", true, "srt", "global-key")]
#[case::deployment_drop("drop_params: true", false, "srt", "global-key")]
#[tokio::test]
async fn groq_gateway_upload(
    #[case] options: &str,
    #[case] global_drop: bool,
    #[case] format: &str,
    #[case] key: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: voice\n    litellm_params: {{model: groq/whisper-large-v3, api_base: 'http://{address}/v1', {options}}}\nlitellm_settings: {{api_key: global-key, drop_params: {global_drop}}}\n"
    );
    let app = groq_app(&source);
    let (result, sent) = tokio::join!(
        app.oneshot(groq_upload(format)),
        serve(listener, 200, r#"{"text":"Hello"}"#)
    );
    assert_eq!(result.expect("response").status(), StatusCode::OK, "{sent}");
    assert!(sent.starts_with("POST /v1/audio/transcriptions "), "{sent}");
    assert!(
        sent.to_ascii_lowercase()
            .contains(&format!("authorization: bearer {key}\r\n"))
    );
    assert!(!sent.contains("private-org"));
    assert!(!sent.contains("openai-only"));
    assert!(sent.contains("\r\n\r\nwhisper-large-v3\r\n"));
    assert!(sent.contains("\r\n\r\nen\r\n"));
    assert!(sent.contains("\r\n\r\nrecording\r\n"));
    if format == "srt" {
        assert!(!sent.contains("response_format"));
    } else {
        assert!(sent.contains("\r\n\r\nverbose_json\r\n"));
    }
}

#[tokio::test]
async fn groq_gateway_refuses_srt_before_transport() {
    let app = groq_app(
        "model_list:\n  - model_name: voice\n    litellm_params: {model: groq/whisper-large-v3, api_base: 'http://127.0.0.1:9', api_key: groq-key}\n",
    );
    let response = app.oneshot(groq_upload("srt")).await.expect("response");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 8192).await.expect("body");
    let raw = str::from_utf8(&bytes).expect("utf8 body");
    assert!(
        raw.contains("Groq doesn't support response_format=srt"),
        "{raw}"
    );
    assert!(raw.contains("\"param\":null"), "{raw}");
    let body: AnswerBody = serde_json::from_slice(&bytes).expect("error body");
    let error = body.error.expect("unsupported parameters");
    assert_eq!(error.kind.as_deref(), Some("None"));
    assert_eq!(error.code.as_deref(), Some("400"));
}

#[tokio::test]
async fn groq_gateway_cannot_use_an_openai_key() {
    let app = groq_app(
        "model_list:\n  - model_name: voice\n    litellm_params: {model: groq/whisper-large-v3, api_base: 'http://127.0.0.1:9'}\nlitellm_settings: {openai_key: openai-global}\n",
    );
    let response = app.oneshot(groq_upload("json")).await.expect("response");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 8192).await.expect("body");
    let raw = str::from_utf8(&bytes).expect("utf8 body");
    assert!(
        raw.contains("the transcription API key is not set"),
        "{raw}"
    );
}
