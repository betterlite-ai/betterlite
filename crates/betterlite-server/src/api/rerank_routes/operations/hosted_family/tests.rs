#![cfg(test)]

use super::sources::Sources;
use betterlite_azure::credentials::source::CredentialSources as _;
use rstest::rstest;
use std::collections::BTreeMap;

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
    let settings = "litellm_settings: {huggingface_key: global, api_base: 'http://127.0.0.1:1'}";
    let deployment = Deployment::new(HUB, "      api_key: ''", settings);
    deployment.answer(SHORT_BASE, &format!("http://{}/hub", server.address));
    deployment.call("", 200).await;
    deployment.assert_reads(&[SHORT_BASE]);
    assert_post(server, "/hub/rerank", Some("Bearer global"), HUB_BODY);
}

#[rstest]
#[case::absent("", &[AZURE_KEY])]
#[case::empty("      api_key: ''", &[])]
#[tokio::test]
async fn hosted_azure_entra(#[case] key: &str, #[case] reads: &[&str]) {
    let server = upstream("200 OK", RESULTS);
    let params = format!("      api_base: http://{}\n{key}", server.address);
    let deployment = Deployment::new(
        AZURE,
        &params,
        "environment_variables: {AZURE_AD_TOKEN: entra}",
    );
    if reads.is_empty() {
        deployment.answer(AZURE_KEY, "ignored");
    }
    deployment.call("", 200).await;
    deployment.assert_reads(reads);
    assert_post(server, "/v1/rerank", Some("Bearer entra"), AZURE_BODY);
}

#[test]
fn hosted_default_source() {
    let env = BTreeMap::new();
    assert!(Sources(&env).default_credential("scope").is_some());
}

const UNAVAILABLE: &str = "Azure token unavailable";

#[rstest]
#[case::client_secret(
    "AZURE_TENANT_ID: tenant, AZURE_CLIENT_SECRET: confidential",
    false,
    UNAVAILABLE
)]
#[case::password(
    "AZURE_USERNAME: guest, AZURE_PASSWORD: confidential",
    false,
    UNAVAILABLE
)]
#[case::refresh("AZURE_CREDENTIAL: ClientSecretCredential", true, UNAVAILABLE)]
#[case::oidc(
    "AZURE_TENANT_ID: tenant, AZURE_AD_TOKEN: oidc/gcp/aud",
    false,
    "no OIDC source is configured"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hosted_azure_sources(
    #[case] variables: &str,
    #[case] refresh: bool,
    #[case] message: &str,
) {
    let settings = format!(
        "litellm_settings: {{enable_azure_ad_token_refresh: {refresh}}}\nenvironment_variables: {{AZURE_AUTHORITY_HOST: 'http://127.0.0.1:1', AZURE_CLIENT_ID: app, {variables}}}"
    );
    let deployment = Deployment::new(AZURE, "      api_base: http://127.0.0.1:1", &settings);
    let body = deployment.call("", 500).await;
    let error = error_body(&body);
    assert!(error_text(&error, "message").contains(message), "{body:?}");
    deployment.assert_reads(&[AZURE_KEY]);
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
