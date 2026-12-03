use rstest::rstest;
use serde::Deserialize;

use super::*;

const HOSTED_CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
const HOSTED_CHAT_REPLY: &str = r#"{"id":"chat-reply","object":"chat.completion","created":1,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const HOSTED_CHAT_STREAM_WITH_USAGE: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);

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
    "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together("together_ai", "together_ai/meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[tokio::test]
async fn text_endpoint_platforms_stay_unavailable(#[case] name: &str, #[case] slug: &str) {
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {slug}, api_base: 'http://127.0.0.1:1/v1', api_key: oracle-key}}\n"
    );
    let state = state_for(&config(&source));
    let request = Request::post("/v1/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer oracle-master")
        .body(Body::from(r#"{"model":"hosted-text","prompt":"hello"}"#))
        .expect("request");
    let response = routes(&state)
        .oneshot(request)
        .await
        .expect("route response");
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED, "{name}");
    let body = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("response body");
    let reply: UnavailableReply = serde_json::from_slice(&body).expect("error json");
    assert_eq!(reply.error.error_type, "UnavailableAdapter", "{name}");
    assert_eq!(reply.error.message, name);
}

#[derive(Deserialize)]
struct UnavailableReply {
    error: UnavailableError,
}

#[derive(Deserialize)]
struct UnavailableError {
    #[serde(rename = "type")]
    error_type: String,
    message: String,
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
