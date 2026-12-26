#![cfg(test)]

use rstest::rstest;

use super::super::dashscope::tests::{Deployment, RESULTS, assert_post, upstream};
use crate::api::rerank_routes::tests::{error_body, error_text};

const HUB: &str = "huggingface/BAAI/bge-reranker-v2-m3";
const AZURE: &str = "azure_ai/cohere-rerank-v3-english";
const FIREWORKS: &str = "fireworks_ai/qwen3-reranker-8b";
const HUB_REPLY: &str = r#"[{"index":1,"score":0.8}]"#;
const FIRE_REPLY: &str = r#"{"id":"fire","data":[{"index":1,"relevance_score":0.5,"document":"b"}],"usage":{"total_tokens":8,"prompt_tokens":6,"completion_tokens":2}}"#;
const HUB_BODY: &str = r#"{"query":"q","texts":["a","b"],"top_n":1,"return_text":false,"raw_scores":false,"truncate":false,"truncation_direction":"Right"}"#;
const AZURE_BODY: &str = r#"{"model":"cohere-rerank-v3-english","query":"q","documents":["a","b"],"top_n":1,"return_documents":false}"#;
const FIRE_BODY: &str = r#"{"model":"fireworks/qwen3-reranker-8b","query":"q","documents":["a","b"],"top_n":1,"return_documents":false}"#;
const HUB_KEY: &str = "HUGGINGFACE_API_KEY";
const SHORT_BASE: &str = "HF_API_BASE";
const LONG_BASE: &str = "HUGGINGFACE_API_BASE";
const AZURE_KEY: &str = "AZURE_AI_API_KEY";

#[rstest]
#[case::huggingface(HUB, HUB_REPLY, "/rerank", HUB_BODY)]
#[case::azure_ai(AZURE, RESULTS, "/v1/rerank", AZURE_BODY)]
#[case::fireworks_ai(FIREWORKS, FIRE_REPLY, "/inference/v1/rerank", FIRE_BODY)]
#[tokio::test]
async fn hosted_explicit(
    #[case] model: &str,
    #[case] reply: &str,
    #[case] path: &str,
    #[case] body: &str,
) {
    let server = upstream("200 OK", reply);
    let params = format!(
        "      api_key: deployed\n      api_base: http://{}",
        server.address
    );
    let deployment = Deployment::new(model, &params, "");
    deployment.call("", 200).await;
    deployment.assert_reads(&[]);
    assert_post(server, path, Some("Bearer deployed"), body);
}

#[tokio::test]
async fn hosted_hub_live() {
    let deployment = Deployment::new(HUB, "", "");
    let first = upstream("200 OK", HUB_REPLY);
    deployment.answer(HUB_KEY, "live");
    deployment.answer(SHORT_BASE, &format!("http://{}/v2", first.address));
    deployment.call("", 200).await;
    deployment.assert_reads(&[HUB_KEY, SHORT_BASE]);
    assert_post(first, "/v2/rerank", Some("Bearer live"), HUB_BODY);

    let second = upstream("200 OK", HUB_REPLY);
    deployment.answer(HUB_KEY, "");
    deployment.answer(SHORT_BASE, "");
    deployment.answer(LONG_BASE, &format!("http://{}/rerank/", second.address));
    deployment.call("", 200).await;
    deployment.assert_reads(&[HUB_KEY, SHORT_BASE, HUB_KEY, SHORT_BASE, LONG_BASE]);
    assert_post(second, "/rerank", None, HUB_BODY);
}

#[tokio::test]
async fn hosted_hub_globals() {
    let server = upstream("200 OK", HUB_REPLY);
    let settings = format!(
        "litellm_settings:\n  huggingface_key: global\n  api_base: http://{}",
        server.address
    );
    let deployment = Deployment::new(HUB, "      api_key: ''", &settings);
    deployment.call("", 200).await;
    deployment.assert_reads(&[]);
    assert_post(server, "/rerank", Some("Bearer global"), HUB_BODY);
}

#[rstest]
#[case::live("vault", "Bearer vault")]
#[case::global("", "Bearer global")]
#[tokio::test]
async fn hosted_azure_live(#[case] answer: &str, #[case] auth: &str) {
    let server = upstream("200 OK", RESULTS);
    let deployment = Deployment::new(AZURE, "", "litellm_settings:\n  azure_key: global");
    deployment.answer(
        "AZURE_AI_API_BASE",
        &format!("http://{}/providers/cohere/v2/", server.address),
    );
    deployment.answer(AZURE_KEY, answer);
    deployment.call("", 200).await;
    deployment.assert_reads(&["AZURE_AI_API_BASE", AZURE_KEY]);
    assert_post(
        server,
        "/providers/cohere/v2/rerank",
        Some(auth),
        AZURE_BODY,
    );
}

#[tokio::test]
async fn hosted_fireworks_chain() {
    let server = upstream("200 OK", RESULTS);
    let params = format!("      api_base: http://{}/v1", server.address);
    let deployment = Deployment::new(FIREWORKS, &params, "");
    deployment.answer("FIREWORKS_AI_TOKEN", "token");
    deployment
        .call(
            r#","rank_fields":["text"],"max_chunks_per_doc":8,"max_tokens_per_doc":16"#,
            200,
        )
        .await;
    deployment.assert_reads(&[
        "FIREWORKS_API_KEY",
        "FIREWORKS_AI_API_KEY",
        "FIREWORKSAI_API_KEY",
        "FIREWORKS_AI_TOKEN",
    ]);
    assert_post(server, "/v1/rerank", Some("Bearer token"), FIRE_BODY);
}

#[tokio::test]
async fn hosted_bad_request() {
    let server = upstream("400 Bad Request", r#"{"message":"invalid input"}"#);
    let params = format!(
        "      api_key: deployed\n      api_base: http://{}/v2/rerank/",
        server.address
    );
    let deployment = Deployment::new(AZURE, &params, "");
    let bytes = deployment.call("", 400).await;
    assert_eq!(error_text(&error_body(&bytes), "code"), "400");
    deployment.assert_reads(&[]);
    assert_post(server, "/v2/rerank", Some("Bearer deployed"), AZURE_BODY);
}
