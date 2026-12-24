#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use indexmap::IndexMap;

use super::{CopilotModelInfo, CopilotSource, deployment_overlays, region_split};
use crate::api::copilot_responses::model_gate::supports_responses_api;
use crate::api::subscription_dispatch::SubscriptionRuntime;

const RESPONSES_MODEL: &str = "github_copilot/gpt-5.3-codex";
const CHAT_MODEL: &str = "github_copilot/gpt-5.1";
const UNKNOWN_MODEL: &str = "github_copilot/not-in-the-catalog";
const FIRST_MAP: &str = r#"{"github_copilot/first-listed-model": {"litellm_provider": "github_copilot", "mode": "responses", "input_cost_per_token": 1e-06, "output_cost_per_token": 2e-06, "max_input_tokens": 128000, "max_output_tokens": 128000, "max_tokens": 128000}}"#;
const SWAPPED_MAP: &str = r#"{"github_copilot/first-listed-model": {"litellm_provider": "github_copilot", "mode": "chat", "input_cost_per_token": 1e-06, "output_cost_per_token": 2e-06, "max_input_tokens": 128000, "max_output_tokens": 128000, "max_tokens": 128000}, "github_copilot/second-listed-model": {"litellm_provider": "github_copilot", "mode": "responses", "input_cost_per_token": 1e-06, "output_cost_per_token": 2e-06, "max_input_tokens": 128000, "max_output_tokens": 128000, "max_tokens": 128000}}"#;

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the test config loads")
}

fn runtime(config: &Config) -> SubscriptionRuntime {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("a proxied client");
    SubscriptionRuntime::new(config, &client, Arc::new(CatalogStore::bundled()))
}

fn mode_overlay(mode: &str) -> IndexMap<String, Json> {
    IndexMap::from([(String::from("mode"), Json::Text(String::from(mode)))])
}

async fn gate(
    info: &CopilotModelInfo,
    model: &str,
    overlay: Option<&IndexMap<String, Json>>,
) -> bool {
    let snapshot = info.model_cost.load();
    let mut source = CopilotSource {
        info,
        overlay,
        snapshot: &snapshot,
    };
    supports_responses_api(model, &mut source, &snapshot.catalog).await
}

#[tokio::test]
async fn the_catalog_mode_decides_a_model_without_an_overlay() {
    let info = CopilotModelInfo::new(&config("{}"), Arc::new(CatalogStore::bundled()));
    assert!(gate(&info, RESPONSES_MODEL, None).await);
    assert!(!gate(&info, CHAT_MODEL, None).await);
    // a chat-mode model that lists /v1/responses still answers false
    assert!(!gate(&info, "github_copilot/gpt-5.2", None).await);
    assert!(!gate(&info, UNKNOWN_MODEL, None).await);
}

#[tokio::test]
async fn a_deployment_mode_overlay_wins_over_the_catalog() {
    let info = CopilotModelInfo::new(&config("{}"), Arc::new(CatalogStore::bundled()));
    let responses = mode_overlay("responses");
    let chat = mode_overlay("chat");
    assert!(gate(&info, CHAT_MODEL, Some(&responses)).await);
    assert!(!gate(&info, RESPONSES_MODEL, Some(&chat)).await);
}

#[tokio::test]
async fn an_overlay_decides_a_model_the_catalog_never_mapped() {
    let info = CopilotModelInfo::new(&config("{}"), Arc::new(CatalogStore::bundled()));
    let responses = mode_overlay("responses");
    assert!(gate(&info, UNKNOWN_MODEL, Some(&responses)).await);
    assert!(!gate(&info, UNKNOWN_MODEL, Some(&mode_overlay("chat"))).await);
}

#[tokio::test]
async fn the_runtime_gate_answers_from_the_catalog() {
    let runtime = runtime(&config("{}"));
    assert!(runtime.copilot_responses_supported(RESPONSES_MODEL).await);
    assert!(!runtime.copilot_responses_supported(CHAT_MODEL).await);
    assert!(!runtime.copilot_responses_supported(UNKNOWN_MODEL).await);
}

#[test]
fn deployments_overlay_their_model_info_under_the_litellm_model() {
    let config = config(
        "model_list:\n  - model_name: copilot\n    litellm_params:\n      model: github_copilot/gpt-5.3-codex\n    model_info:\n      id: deployment-one\n      access_groups:\n        - team-a\n        - team-b\n",
    );
    let overlays = deployment_overlays(&config);
    let fields = overlays
        .get(RESPONSES_MODEL)
        .expect("the deployment overlay");
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("deployment-one")))
    );
    assert_eq!(
        fields.get("access_groups"),
        Some(&Json::List(vec![
            Json::Text(String::from("team-a")),
            Json::Text(String::from("team-b")),
        ]))
    );
}

#[test]
fn a_later_deployment_overwrites_an_earlier_overlay() {
    let config = config(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: github_copilot/gpt-5.3-codex\n    model_info:\n      id: first-id\n  - model_name: second\n    litellm_params:\n      model: github_copilot/gpt-5.3-codex\n    model_info:\n      id: second-id\n",
    );
    let overlays = deployment_overlays(&config);
    assert_eq!(
        overlays
            .get(RESPONSES_MODEL)
            .and_then(|fields| fields.get("id")),
        Some(&Json::Text(String::from("second-id")))
    );
    assert!(
        !overlays
            .get(RESPONSES_MODEL)
            .expect("the deployment overlay")
            .contains_key("access_groups"),
        "an empty access group list adds no field"
    );
}

#[test]
fn a_deployment_without_a_litellm_model_adds_no_overlay() {
    let config = config("model_list:\n  - model_name: bare\n    model_info:\n      id: bare-id\n");
    assert!(deployment_overlays(&config).is_empty());
}

// core has no bedrock region split, so a mantle name reaches the normalizer table whole
#[test]
fn the_region_split_passes_the_model_through() {
    assert_eq!(region_split("us-east-1/model"), (None, "us-east-1/model"));
}

fn copilot_snapshot(text: &str) -> Arc<CatalogSnapshot> {
    Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(text.as_bytes(), UnknownFields::Reject).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(text.as_bytes()).unwrap()),
        provenance: CatalogProvenance::default(),
    })
}

// a model only the new map lists gets its info, and the entry cached for the old map is gone after the swap
#[tokio::test]
async fn copilot_model_info_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::from(copilot_snapshot(FIRST_MAP)));
    let info = CopilotModelInfo::new(&config("{}"), Arc::clone(&store));
    let first = "github_copilot/first-listed-model";
    let second = "github_copilot/second-listed-model";
    assert!(gate(&info, first, None).await);
    assert!(!gate(&info, second, None).await);
    store.store(copilot_snapshot(SWAPPED_MAP));
    assert!(gate(&info, second, None).await);
    assert!(!gate(&info, first, None).await);
}
