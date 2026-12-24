#![cfg(test)]

use betterlite_http_fixture::server::Serving;

use crate::api::rerank_routes::tests::live_secrets::{Live, assert_body, authorization, provider};
use crate::api::rerank_routes::tests::{error_body, error_text};

const HUGGINGFACE_REPLY: &str = r#"[{"index":1,"score":0.2},{"index":0,"score":0.9}]"#;
const COHERE_REPLY: &str = r#"{"id":"azure-1","results":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"meta":{"billed_units":{"search_units":1}}}"#;
const FIREWORKS_REPLY: &str = r#"{"id":"fireworks-1","data":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"prompt_tokens":3,"total_tokens":3}}"#;
const FIREWORKS_KEYS: [&str; 4] = [
    "FIREWORKS_API_KEY",
    "FIREWORKS_AI_API_KEY",
    "FIREWORKSAI_API_KEY",
    "FIREWORKS_AI_TOKEN",
];
const HOSTED_NAMES: [&str; 10] = [
    "HUGGINGFACE_API_KEY",
    "HF_API_BASE",
    "HUGGINGFACE_API_BASE",
    "AZURE_AI_API_KEY",
    "AZURE_AI_API_BASE",
    "FIREWORKS_API_KEY",
    "FIREWORKS_AI_API_KEY",
    "FIREWORKSAI_API_KEY",
    "FIREWORKS_AI_TOKEN",
    "FIREWORKS_AI_API_BASE",
];

// a server whose manager hosts every name the three configs and their branches may read
fn hosted(answers: &[(&str, &str)]) -> Live {
    Live::new("model_list: []\n", answers, &HOSTED_NAMES)
}

// the call's own key, when it has one, and a base on the mock provider
fn call(key: Option<&str>, serving: &Serving) -> String {
    let key_field = key.map_or_else(String::new, |value| format!(r#","api_key":"{value}""#));
    format!(r#"{key_field},"api_base":"http://{}""#, serving.address)
}

#[tokio::test]
async fn hosted_huggingface_posts_litellm_body_with_the_call_key() {
    let live = hosted(&[]);
    let serving = provider("200 OK", HUGGINGFACE_REPLY);
    let extra = call(Some("hf-call"), &serving);
    let (status, bytes) = live
        .rerank("huggingface/BAAI/bge-reranker-base", &extra)
        .await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /rerank "), "{}", sent.line);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer hf-call"),
        "{}",
        sent.head
    );
    assert_body(
        &sent.body,
        r#"{"raw_scores":false,"truncate":false,"truncation_direction":"Right","query":"q","texts":["a","b"],"return_text":true}"#,
    );
    // get_api_credentials computes the base chain even when it then drops it
    assert_eq!(live.reads(), ["HF_API_BASE", "HUGGINGFACE_API_BASE"]);
}

#[tokio::test]
async fn hosted_huggingface_without_a_key_reads_the_key_then_the_base() {
    let live = hosted(&[
        ("HUGGINGFACE_API_KEY", "vault-hf"),
        ("HF_API_BASE", "http://reader-base.example"),
    ]);
    let serving = provider("200 OK", HUGGINGFACE_REPLY);
    let extra = call(None, &serving);
    let (status, bytes) = live
        .rerank("huggingface/BAAI/bge-reranker-base", &extra)
        .await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    assert_eq!(authorization(serving).as_deref(), Some("Bearer vault-hf"));
    assert_eq!(live.reads(), ["HUGGINGFACE_API_KEY", "HF_API_BASE"]);
}

#[tokio::test]
async fn hosted_azure_ai_posts_cohere_v1_body_to_the_foundry_route() {
    let live = hosted(&[("AZURE_AI_API_KEY", "vault-azure")]);
    let serving = provider("200 OK", COHERE_REPLY);
    let extra = call(Some("azure-call"), &serving);
    let (status, bytes) = live
        .rerank("azure_ai/cohere-rerank-v3-english", &extra)
        .await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /v1/rerank "), "{}", sent.line);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer azure-call"),
        "{}",
        sent.head
    );
    assert_body(
        &sent.body,
        r#"{"model":"cohere-rerank-v3-english","query":"q","documents":["a","b"],"return_documents":true}"#,
    );
    assert!(live.reads().is_empty(), "{:?}", live.reads());
}

#[tokio::test]
async fn hosted_azure_ai_without_a_key_reads_azure_ai_api_key() {
    let live = hosted(&[("AZURE_AI_API_KEY", "vault-azure")]);
    let serving = provider("200 OK", COHERE_REPLY);
    let extra = call(None, &serving);
    let (status, bytes) = live
        .rerank("azure_ai/cohere-rerank-v3-english", &extra)
        .await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer vault-azure")
    );
    assert_eq!(live.reads(), ["AZURE_AI_API_KEY"]);
}

#[tokio::test]
async fn hosted_fireworks_ai_posts_its_prefixed_model_to_inference_rerank() {
    let live = hosted(&[("FIREWORKS_API_KEY", "vault-fireworks")]);
    let serving = provider("200 OK", FIREWORKS_REPLY);
    let extra = call(Some("fireworks-call"), &serving);
    let (status, bytes) = live.rerank("fireworks_ai/qwen3-reranker-8b", &extra).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    let sent = serving.finish().expect("the upstream request");
    assert!(
        sent.line.starts_with("POST /inference/v1/rerank "),
        "{}",
        sent.line
    );
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer fireworks-call"),
        "{}",
        sent.head
    );
    assert_body(
        &sent.body,
        r#"{"model":"fireworks/qwen3-reranker-8b","query":"q","documents":["a","b"],"return_documents":true}"#,
    );
    assert!(live.reads().is_empty(), "{:?}", live.reads());
}

#[tokio::test]
async fn hosted_fireworks_ai_without_a_key_reads_the_four_names_in_the_branch_and_the_config() {
    let live = hosted(&[]);
    let serving = provider("200 OK", FIREWORKS_REPLY);
    let extra = call(None, &serving);
    let (status, bytes) = live.rerank("fireworks_ai/qwen3-reranker-8b", &extra).await;
    assert_ne!(status, 200);
    let message = error_text(&error_body(&bytes), "message");
    assert!(
        message.contains("FIREWORKS_API_KEY is not set"),
        "{message}"
    );
    let expected: Vec<&str> = FIREWORKS_KEYS
        .iter()
        .chain(&FIREWORKS_KEYS)
        .copied()
        .collect();
    assert_eq!(live.reads(), expected);
}

#[tokio::test]
async fn hosted_azure_ai_keeps_a_provider_4xx_status() {
    let live = hosted(&[]);
    let serving = provider("401 Unauthorized", r#"{"message":"invalid api key"}"#);
    let extra = call(Some("azure-call"), &serving);
    let (status, bytes) = live
        .rerank("azure_ai/cohere-rerank-v3-english", &extra)
        .await;
    assert_eq!(status, 401, "{:?}", error_body(&bytes));
    serving.finish().expect("the upstream request");
}
