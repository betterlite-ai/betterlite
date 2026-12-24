#![cfg(test)]

use std::time::Duration;

use betterlite_core::api::request_destination::RequestData;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};

use crate::api::rerank_routes::tests::error_body;
use crate::api::rerank_routes::tests::live_secrets::{Live, authorization};

const REPLY: &str = r#"{"id":"dash-1","results":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;
const FAMILY_NAMES: [&str; 6] = [
    "DASHSCOPE_API_KEY",
    "QWENCLOUD_API_KEY",
    "QWEN_AI_PLATFORM_API_KEY",
    "DASHSCOPE_API_BASE_RERANK",
    "QWENCLOUD_API_BASE_RERANK",
    "QWEN_AI_PLATFORM_API_BASE_RERANK",
];

fn upstream() -> Serving {
    let answer = reply("200 OK", &[("content-type", "application/json")], REPLY);
    serve(answer, Duration::ZERO).expect("the fixture serves")
}

// the reader answers the QwenCloud key and points its rerank base at a fresh upstream
fn pointed(live: &Live, key: &str) -> Serving {
    let serving = upstream();
    live.recording.answers.lock().unwrap().extend([
        (String::from("QWENCLOUD_API_KEY"), String::from(key)),
        (
            String::from("QWENCLOUD_API_BASE_RERANK"),
            format!("http://{}", serving.address),
        ),
    ]);
    serving
}

// a server whose manager hosts every family name and answers the given ones
fn family(answers: &[(&str, &str)]) -> Live {
    Live::new("model_list: []\n", answers, &FAMILY_NAMES)
}

#[tokio::test]
async fn a_dashscope_call_key_and_base_post_the_qwen3_body_to_reranks() {
    let live = family(&[("DASHSCOPE_API_KEY", "vault-key")]);
    let serving = upstream();
    let extra = format!(
        r#","api_key":"sk-call","api_base":"http://{}","top_n":1,"return_documents":true"#,
        serving.address
    );
    let (status, bytes) = live.rerank("dashscope/qwen3-rerank", &extra).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /reranks "), "{}", sent.line);
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer sk-call"),
        "{}",
        sent.head
    );
    let body: RequestData = serde_json::from_str(&sent.body).expect("the provider body");
    let expected: RequestData = serde_json::from_str(
        r#"{"model":"qwen3-rerank","query":"q","documents":["a","b"],"top_n":1,"return_documents":true}"#,
    )
    .expect("the expected body");
    assert_eq!(body, expected);
    assert!(live.reads().is_empty(), "{:?}", live.reads());
}

#[tokio::test]
async fn a_qwencloud_call_without_a_key_reads_the_brand_key_then_its_rerank_base() {
    let live = family(&[
        ("QWENCLOUD_API_KEY", "vault-qwen"),
        ("DASHSCOPE_API_KEY", "vault-dashscope"),
    ]);
    let serving = upstream();
    live.recording.answers.lock().unwrap().insert(
        String::from("QWENCLOUD_API_BASE_RERANK"),
        format!("http://{}/v1", serving.address),
    );
    let (status, bytes) = live.rerank("qwencloud/qwen3-rerank", "").await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /v1/reranks "), "{}", sent.line);
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer vault-qwen"),
        "{}",
        sent.head
    );
    assert_eq!(
        live.reads(),
        ["QWENCLOUD_API_KEY", "QWENCLOUD_API_BASE_RERANK"]
    );
}

#[tokio::test]
async fn an_empty_dashscope_key_is_sent_as_given() {
    let live = family(&[("DASHSCOPE_API_KEY", "vault-key")]);
    let serving = upstream();
    let extra = format!(r#","api_key":"","api_base":"http://{}""#, serving.address);
    assert_eq!(live.rerank("dashscope/qwen3-rerank", &extra).await.0, 200);
    assert_eq!(authorization(serving).as_deref(), Some("Bearer"));
    assert!(live.reads().is_empty(), "{:?}", live.reads());
}

#[tokio::test]
async fn an_empty_qwen_ai_platform_key_falls_through_to_its_names() {
    let live = family(&[("QWEN_AI_PLATFORM_API_KEY", "vault-platform")]);
    let serving = upstream();
    let extra = format!(r#","api_key":"","api_base":"http://{}""#, serving.address);
    assert_eq!(
        live.rerank("qwen_ai_platform/qwen3-rerank", &extra).await.0,
        200
    );
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer vault-platform")
    );
    assert_eq!(live.reads(), ["QWEN_AI_PLATFORM_API_KEY"]);
}

#[tokio::test]
async fn a_changed_reader_answer_reaches_the_next_dashscope_call() {
    let live = family(&[]);
    let first = pointed(&live, "first-key");
    assert_eq!(live.rerank("qwencloud/qwen3-rerank", "").await.0, 200);
    assert_eq!(authorization(first).as_deref(), Some("Bearer first-key"));
    let second = pointed(&live, "rotated-key");
    assert_eq!(live.rerank("qwencloud/qwen3-rerank", "").await.0, 200);
    assert_eq!(authorization(second).as_deref(), Some("Bearer rotated-key"));
}

#[tokio::test]
async fn no_key_anywhere_answers_the_brand_missing_key_text() {
    let live = family(&[]);
    let (status, bytes) = live.rerank("qwen_ai_platform/qwen3-rerank", "").await;
    assert_ne!(status, 200);
    let message = format!("{:?}", error_body(&bytes));
    assert!(
        message.contains("Qianwen AI Platform API key is required."),
        "{message}"
    );
    assert_eq!(
        live.reads(),
        ["QWEN_AI_PLATFORM_API_KEY", "DASHSCOPE_API_KEY"]
    );
}
