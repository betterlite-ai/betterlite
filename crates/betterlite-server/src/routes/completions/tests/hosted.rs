use rstest::rstest;

use super::*;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::azure_runtime;
use betterlite_models::{decisions::Json, model_registration::JsonObject};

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
#[case::literal("openai/gpt-oss-20b")]
#[case::environment("os.environ/TEXT_BASE_MODEL")]
#[tokio::test]
async fn configured_base_model_supports_reasoning_on_a_hosted_model(#[case] hint: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: together_ai/custom, base_model: '{hint}', api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([(
            "TEXT_BASE_MODEL".to_owned(),
            "openai/gpt-oss-20b".to_owned(),
        )]),
    }
    .load(&source)
    .expect("hosted config");
    let result = answered(
        state_for(&loaded),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","reasoning_effort":"low"}"#,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.raw);
    assert!(result.sent.contains(r#""model":"custom""#));
    assert!(!result.sent.contains("base_model"));
}

#[test]
fn dynamic_deployment_preserves_configured_base_model() {
    let loaded = config(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {model: together_ai/custom, api_key: oracle-key}\n",
    );
    let state = state_for(&loaded);
    let rows = RowInputs::new(
        &loaded,
        BTreeMap::new(),
        Arc::clone(&state.executor.model_cost),
        Arc::new(azure_runtime::build(&loaded)),
    );
    let params = JsonObject::from([(
        "base_model".to_owned(),
        Json::Text("openai/gpt-oss-20b".to_owned()),
    )]);
    let resolved = rows.resolve(&loaded.model_list[0], &params).unwrap();
    assert_eq!(resolved.base_model, params.get("base_model").cloned());
}

#[rstest]
#[case::direct(r#""base_model":"openai/gpt-oss-20b""#)]
#[case::metadata(r#""model_info":{"base_model":"openai/gpt-oss-20b"}"#)]
#[tokio::test]
async fn caller_base_model_supports_reasoning_on_a_hosted_model(#[case] hint: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: together_ai/custom, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let body = format!(
        r#"{{"model":"hosted-text","prompt":"hello","reasoning_effort":"low","extra_headers":{{"Authorization":"Bearer caller-credential"}},{hint}}}"#
    );
    let answer = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        &body,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.raw);
    let (headers, body) = answer.sent.split_once("\r\n\r\n").unwrap();
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer caller-credential")
    );
    assert!(body.contains(r#""model":"custom""#));
    assert!(!body.contains("caller-credential"));
    assert!(!body.contains("base_model"));
}

#[tokio::test]
async fn chat_bridge_keeps_text_credentials_in_headers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: text-completion-openai/gpt-3.5-turbo-instruct, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answer = answered(
        state_for(&config(&source)),
        listener,
        "/v1/chat/completions",
        r#"{"model":"hosted-text","messages":[{"role":"user","content":"hello"}],"extra_headers":{"Authorization":"Bearer bridge-credential"}}"#,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.raw);
    let (headers, body) = answer.sent.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("POST /v1/completions "));
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer bridge-credential")
    );
    assert!(body.contains(r#""prompt":"hello""#));
    assert!(!body.contains("bridge-credential"));
}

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
