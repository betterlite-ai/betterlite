use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::deployment_filters::OrderedDeployment;
use rstest::rstest;

use super::adapters::{self, FOUNDRY, check_body};
use super::{assert_mock, config_for, exchange, installed, post};
use crate::proxy_router::tests::router_over;

const PRIORITIZED: &str = "- {model_name: emb-*, model_info: {id: starred}, litellm_params: {model: huggingface/org/embed, api_key: own, order: 2, mock_response: [1]}}
- {model_name: spare, model_info: {id: spare}, litellm_params: {model: huggingface/org/spare, api_key: own, order: 1, mock_response: [2]}}";
const GROUP: &str = "router_settings:\n  routing_groups:\n  - {group_name: vectors, models: [emb-*, spare], routing_strategy: priority, model_priorities: {emb-*: 1, spare: 2}}";

fn foundry(pattern: &str, backend: &str, extra: &str) -> (Router, Serving) {
    let upstream = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: '{pattern}', litellm_params: {{model: '{backend}', {extra}api_key: own, api_base: 'http://{}'}}}}",
        upstream.address
    );
    (adapters::routes(installed(&list, &list)), upstream)
}

// The answer echoes the requested model, so only the body the loopback Foundry receives shows what was sent.
async fn foundry_model(
    pattern: &str,
    backend: &str,
    extra: &str,
    model: &str,
) -> (HeaderMap, String) {
    let (router, upstream) = foundry(pattern, backend, extra);
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let (headers, _) = exchange(router, &body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /embeddings HTTP/1.1");
    (headers, sent.body)
}

#[tokio::test]
async fn catch_all_strips_provider() {
    let provider = "custom_llm_provider: azure_ai, ";
    let (_, sent) = foundry_model("*", "*", provider, "azure_ai/embed").await;
    check_body(&sent, r#"{"model":"embed","input":"hello"}"#);
}

#[tokio::test]
async fn excess_captures_use_request() {
    let backend = "azure_ai/deployments/*";
    let (_, sent) = foundry_model("azure_ai/*/*", backend, "", "azure_ai/org/embed").await;
    check_body(&sent, r#"{"model":"org/embed","input":"hello"}"#);
}

// the response names the expansion before get_llm_provider qualifies it, and Foundry gets the text after the provider
#[rstest]
#[case::path("*/*", "azure_ai/deployments/*", "org/embed", "org/embed", "org/embed")]
#[case::single_component("*-*", "azure_ai/deployments/*", "org-embed", "org-embed", "org-embed")]
#[case::repeated_prefix("*/*", "azure_ai/azure_ai/*", "org/embed", "org/embed", "org/embed")]
#[case::environ_literal(
    "emb-*",
    "azure_ai/os.environ/*",
    "emb-key",
    "azure_ai/os.environ/key",
    "os.environ/key"
)]
#[tokio::test]
async fn declared_provider_qualifies_fallback(
    #[case] pattern: &str,
    #[case] backend: &str,
    #[case] model: &str,
    #[case] named: &str,
    #[case] sent: &str,
) {
    let provider = "custom_llm_provider: azure_ai, ";
    let (headers, body) = foundry_model(pattern, backend, provider, model).await;
    assert_eq!(headers["x-litellm-model-name"], named);
    check_body(&body, &format!(r#"{{"model":"{sent}","input":"hello"}}"#));
}

#[tokio::test]
async fn bare_provider_is_refused() {
    let (router, upstream) = foundry("*", "*", "custom_llm_provider: azure_ai, ");
    let body = r#"{"model":"azure_ai","input":"hello"}"#;
    let answer = post(router, body, StatusCode::BAD_REQUEST).await;
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    let error = &envelope["error"];
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error["code"], "400");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn priority_keeps_wildcard() {
    let state = installed(PRIORITIZED, PRIORITIZED);
    let grouped = config_for(&format!("model_list:\n{PRIORITIZED}\n{GROUP}"));
    let next = router_over(&grouped, serde_saphyr::from_str(PRIORITIZED).unwrap());
    let router = state.shared.router.get().unwrap();
    *router.indexes.write().unwrap() = next.indexes_snapshot();
    let body = r#"{"model":"vectors","input":"hello"}"#;
    assert_mock(adapters::routes(state), body, "starred", &[1.0_f64]).await;
    let catalog = router.catalog_snapshot();
    let orders: Vec<_> = catalog
        .models
        .iter()
        .map(OrderedDeployment::order)
        .collect();
    assert_eq!(orders, [Some(2_i64), Some(1_i64)]);
}
