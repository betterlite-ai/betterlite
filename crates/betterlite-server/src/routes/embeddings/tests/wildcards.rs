use std::time::Duration;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::deployment_filters::OrderedDeployment;
use rstest::rstest;

use super::adapters::{self, FOUNDRY, check_body};
use super::{assert_mock, config_for, exchange, installed};
use crate::proxy_router::tests::router_over;

const PRIORITIZED: &str = "- {model_name: emb-*, model_info: {id: starred}, litellm_params: {model: huggingface/org/embed, api_key: own, order: 2, mock_response: [1]}}
- {model_name: spare, model_info: {id: spare}, litellm_params: {model: huggingface/org/spare, api_key: own, order: 1, mock_response: [2]}}";
const GROUP: &str = "router_settings:\n  routing_groups:\n  - {group_name: vectors, models: [emb-*, spare], routing_strategy: priority, model_priorities: {emb-*: 1, spare: 2}}";

// The answer echoes the requested model, so only the body the loopback Foundry receives shows what was sent.
async fn foundry_model(pattern: &str, backend: &str, extra: &str, model: &str) -> String {
    let upstream = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let list = format!(
        "- {{model_name: '{pattern}', litellm_params: {{model: '{backend}', {extra}api_key: own, api_base: 'http://{}'}}}}",
        upstream.address
    );
    let router = adapters::routes(installed(&list, &list));
    let body = format!(r#"{{"model":"{model}","input":"hello"}}"#);
    let _answer = exchange(router, &body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /embeddings HTTP/1.1");
    sent.body
}

#[tokio::test]
async fn catch_all_strips_provider() {
    let provider = "custom_llm_provider: azure_ai, ";
    let sent = foundry_model("*", "*", provider, "azure_ai/embed").await;
    check_body(&sent, r#"{"model":"embed","input":"hello"}"#);
}

#[tokio::test]
async fn excess_captures_use_request() {
    let backend = "azure_ai/deployments/*";
    let sent = foundry_model("azure_ai/*/*", backend, "", "azure_ai/org/embed").await;
    check_body(&sent, r#"{"model":"org/embed","input":"hello"}"#);
}

// get_llm_provider qualifies the fallback once and leaves a bare provider name as the model it sends
#[rstest]
#[case::qualified_template("*/*", "azure_ai/deployments/*", "org/embed", "org/embed")]
#[case::bare_provider("*", "*", "azure_ai", "azure_ai")]
#[tokio::test]
async fn declared_provider_qualifies_expansion(
    #[case] pattern: &str,
    #[case] backend: &str,
    #[case] model: &str,
    #[case] sent: &str,
) {
    let provider = "custom_llm_provider: azure_ai, ";
    let body = foundry_model(pattern, backend, provider, model).await;
    check_body(&body, &format!(r#"{{"model":"{sent}","input":"hello"}}"#));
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
