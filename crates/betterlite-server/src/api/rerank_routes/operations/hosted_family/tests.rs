#![cfg(test)]

use betterlite_http_fixture::server::Serving;
use rstest::rstest;

use crate::api::rerank_routes::tests::live_secrets::{Live, assert_body, authorization, provider};
use crate::api::rerank_routes::tests::{error_body, error_text};

const HUGGINGFACE: &str = "huggingface/BAAI/bge-reranker-base";
const AZURE_AI: &str = "azure_ai/cohere-rerank-v3-english";
const FIREWORKS_AI: &str = "fireworks_ai/qwen3-reranker-8b";
const HUGGINGFACE_REPLY: &str = r#"[{"index":1,"score":0.2},{"index":0,"score":0.9}]"#;
const COHERE_REPLY: &str = r#"{"id":"azure-1","results":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"meta":{"billed_units":{"search_units":1}}}"#;
const FIREWORKS_REPLY: &str = r#"{"id":"fireworks-1","data":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"prompt_tokens":3,"total_tokens":3}}"#;
const RETURN_DOCUMENTS: &str = r#","return_documents":true"#;
const HUGGINGFACE_BODY: &str = r#"{"raw_scores":false,"truncate":false,"truncation_direction":"Right","query":"q","texts":["a","b"],"return_text":true}"#;
const AZURE_AI_BODY: &str = r#"{"model":"cohere-rerank-v3-english","query":"q","documents":["a","b"],"return_documents":true}"#;
const FIREWORKS_AI_BODY: &str = r#"{"model":"fireworks/qwen3-reranker-8b","query":"q","documents":["a","b"],"return_documents":true}"#;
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

// get_api_credentials computes Hugging Face's base chain even with a key, then drops it
#[rstest]
#[case::huggingface(HUGGINGFACE, HUGGINGFACE_REPLY, "/rerank", ("", r#"{"raw_scores":false,"truncate":false,"truncation_direction":"Right","query":"q","texts":["a","b"]}"#), &["HF_API_BASE", "HUGGINGFACE_API_BASE"])]
#[case::azure_ai(AZURE_AI, COHERE_REPLY, "/v1/rerank", ("", r#"{"model":"cohere-rerank-v3-english","query":"q","documents":["a","b"]}"#), &[])]
#[case::fireworks_ai(FIREWORKS_AI, FIREWORKS_REPLY, "/inference/v1/rerank", ("", r#"{"model":"fireworks/qwen3-reranker-8b","query":"q","documents":["a","b"]}"#), &[])]
#[case::huggingface_with_documents(HUGGINGFACE, HUGGINGFACE_REPLY, "/rerank", (RETURN_DOCUMENTS, HUGGINGFACE_BODY), &["HF_API_BASE", "HUGGINGFACE_API_BASE"])]
#[case::azure_ai_with_documents(AZURE_AI, COHERE_REPLY, "/v1/rerank", (RETURN_DOCUMENTS, AZURE_AI_BODY), &[])]
#[case::fireworks_ai_with_documents(FIREWORKS_AI, FIREWORKS_REPLY, "/inference/v1/rerank", (RETURN_DOCUMENTS, FIREWORKS_AI_BODY), &[])]
#[tokio::test]
async fn hosted_call_key_and_base_post_litellm_request(
    #[case] model: &str,
    #[case] reply: &str,
    #[case] path: &str,
    #[case] projection: (&str, &str),
    #[case] reads: &[&str],
) {
    let live = hosted(&[]);
    let serving = provider("200 OK", reply);
    let (options, body) = projection;
    let mut extra = call(Some("call-key"), &serving);
    extra.push_str(options);
    let (status, bytes) = live.rerank(model, &extra).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    let sent = serving.finish().expect("the upstream request");
    let line = format!("POST {path} ");
    assert!(sent.line.starts_with(&line), "{}", sent.line);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer call-key"),
        "{}",
        sent.head
    );
    assert_body(&sent.body, body);
    assert_eq!(live.reads(), reads);
}

#[rstest]
#[case::huggingface(HUGGINGFACE, HUGGINGFACE_REPLY, &[("HUGGINGFACE_API_KEY", "vault-key"), ("HF_API_BASE", "http://reader-base.example")], &["HUGGINGFACE_API_KEY", "HF_API_BASE"])]
#[case::azure_ai(AZURE_AI, COHERE_REPLY, &[("AZURE_AI_API_KEY", "vault-key")], &["AZURE_AI_API_KEY"])]
#[tokio::test]
async fn hosted_call_without_a_key_sends_the_reader_key(
    #[case] model: &str,
    #[case] reply: &str,
    #[case] answers: &[(&str, &str)],
    #[case] reads: &[&str],
) {
    let live = hosted(answers);
    let serving = provider("200 OK", reply);
    let (status, bytes) = live.rerank(model, &call(None, &serving)).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    assert_eq!(authorization(serving).as_deref(), Some("Bearer vault-key"));
    assert_eq!(live.reads(), reads);
}

#[tokio::test]
async fn hosted_fireworks_ai_without_a_key_reads_the_four_names_in_the_branch_and_the_config() {
    let live = hosted(&[]);
    let serving = provider("200 OK", FIREWORKS_REPLY);
    let (status, bytes) = live.rerank(FIREWORKS_AI, &call(None, &serving)).await;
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
    let (status, bytes) = live
        .rerank(AZURE_AI, &call(Some("call-key"), &serving))
        .await;
    assert_eq!(status, 401, "{:?}", error_body(&bytes));
    serving.finish().expect("the upstream request");
}
