#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use super::registrations::RouterRegistrations;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::catalog_source;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::reload::{AdoptionFailure, ReloadOutcome, RuntimeRegistrations as _};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::compatible_models::TokenLimits;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::types::DiscoveredDeploymentModelInfo;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::model_info::{
    RouterMetadata, RouterModelInfoLookup as _,
};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_ops::periodic_reloads::sources::{
    self, ModelCostMapSource as _, catalog_service,
};
use futures_util::FutureExt as _;
use serde_json::Number;
use uuid::Uuid;

use super::handle::RouterHandle;
use super::router::ProxyRouter;
use super::source::{self, ProxyRouterModelInfo};
use crate::model_info_search::enrich::{ModelInfoCatalog as _, RouterSource as _};

const OPENAI_KEY: &str = "OPENAI_KEY";

pub(crate) const TEAM_PUBLIC: &str = "team-special";

pub(crate) const TEAM_WILDCARD: &str = "team-wild-*";

const CONFIG: &str = r#"
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_key: os.environ/OPENAI_KEY
  - model_name: chat
    litellm_params:
      model: azure/gpt-4o
      api_base: https://azure.example/v1
      api_version: "2024-02-01"
      ssl_verify: false
  - model_name: "wild-*"
    litellm_params:
      model: anthropic/claude-3-5-sonnet-20240620
  - model_name: broken
    litellm_params:
      api_base: https://broken.example
router_settings:
  routing_strategy: simple-shuffle
  num_retries: 2
  model_group_alias:
    chat-alias: chat
    hidden-alias:
      model: chat
      hidden: true
  routing_groups:
    - group_name: cheap
      models:
        - chat
      routing_strategy: simple-shuffle
"#;

// An openai deployment the bundled cost map does not know; B10259 still registers its backend key.
const UNCATALOGED_CONFIG: &str = "
model_list:
  - model_name: uncataloged
    litellm_params:
      model: openai/not-in-the-cost-map
";

// An openai deployment the bundled cost map knows, with its own model_info id.
const MAPPED_CONFIG: &str = "
model_list:
  - model_name: mapped
    litellm_params:
      model: openai/gpt-4o-mini
    model_info:
      id: mapped-id
";

// The fixture config as the production loader reads it, with the one environment entry its api_key names.
pub(crate) fn load_config() -> Config {
    let environment = BTreeMap::from([(OPENAI_KEY.to_owned(), "sk-test".to_owned())]);
    ConfigLoader {
        lookup: environment,
    }
    .load(CONFIG)
    .expect("the fixture config loads")
}

pub(crate) fn router_from_config(config: &Config, cache_enabled: bool) -> ProxyRouter {
    let parts = RouterParts::from_config(config, cache_enabled, RouterConstruction::default());
    ProxyRouter::build(parts).expect("the fixture router builds")
}

// A router over a config's settings and the given deployments, every raw key kept, as startup and the database sync build one.
pub(crate) fn router_over(config: &Config, entries: Vec<ModelEntry>) -> ProxyRouter {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    parts.entries = entries;
    ProxyRouter::build(parts).expect("the fixture router builds")
}

// The deployment id of one backend model, as a team row and the views name it.
pub(crate) fn model_id_of(router: &ProxyRouter, backend_model: &str) -> String {
    let snapshot = router.catalog_snapshot();
    let found = snapshot
        .models
        .iter()
        .find(|spec| litellm_model(spec) == backend_model)
        .and_then(DeploymentSpec::id)
        .expect("the fixture lists the backend model");
    found.to_owned()
}

// Team deployments as the database rows carry them: config.yaml cannot name team fields yet.
pub(crate) fn install_team_deployments(router: &ProxyRouter) {
    let snapshot = router.catalog_snapshot();
    let mut catalog = (*snapshot).clone();
    for spec in [team_deployment(TEAM_PUBLIC), team_deployment(TEAM_WILDCARD)] {
        catalog
            .index_patterns(&spec)
            .expect("the team deployment indexes");
        catalog.push(spec);
    }
    let mut held = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    *held = Arc::new(catalog);
    drop(held);
}

fn team_deployment(public_name: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let mut info = JsonObject::new();
    info.insert("team_id".to_owned(), Json::Text("team-a".to_owned()));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text(public_name.to_owned()),
    );
    DeploymentSpec::new(
        "team-deployment".to_owned(),
        params,
        info,
        JsonObject::new(),
        || Uuid::new_v4().to_string(),
    )
    .expect("the team deployment builds")
}

#[tokio::test]
async fn model_info_ports_answer() {
    let config = load_config();
    let router = Arc::new(router_from_config(&config, false));
    let ports = ProxyRouterModelInfo {
        router: Arc::clone(&router),
    };
    let port = ports.model_info("gpt-4o", Some("openai")).await;
    let direct = router.model_info("gpt-4o", Some("openai"));
    assert_eq!(port, direct);
    assert!(direct.is_some());
    let snapshot = router.catalog_snapshot();
    let id = model_id_of(&router, "openai/gpt-4o");
    let index = *snapshot
        .id_index
        .get(&id)
        .expect("the deployment is indexed by its id");
    router.discovery.store(
        &id,
        DiscoveredDeploymentModelInfo {
            catalog: Arc::clone(&snapshot),
            index,
            limits: TokenLimits {
                max_tokens: None,
                max_input_tokens: Some(1234),
                max_output_tokens: None,
            },
        },
    );
    let discovered = ports.discovered_model_info(Some(&id));
    assert_eq!(
        discovered.get("max_input_tokens"),
        Some(&Json::Number(Number::from(1234_u64)))
    );
    assert!(ports.discovered_model_info(Some("no-such-id")).is_empty());
    assert!(ports.async_client_name(Some(&id)).is_none());
}

#[tokio::test]
async fn model_info_port_reads_the_fireworks_account_entry() {
    let config = load_config();
    let router = Arc::new(router_from_config(&config, false));
    let ports = ProxyRouterModelInfo {
        router: Arc::clone(&router),
    };
    let fireworks = ports
        .model_info("llama-v3p1-8b-instruct", Some("fireworks_ai"))
        .await
        .expect("the bundled fireworks account entry is mapped");
    assert_eq!(
        fireworks.get("supports_function_calling"),
        Some(&Json::Bool(false))
    );
}

#[test]
fn group_info_lists_parameters() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(UNCATALOGED_CONFIG)
    .expect("the uncataloged config loads");
    let router = Arc::new(router_from_config(&config, false));
    let info = source::model_group_info(&router, "uncataloged")
        .expect("the group info read succeeds")
        .expect("the group resolves");
    let names = info
        .supported_openai_params
        .expect("the unmapped openai deployment lists parameters");
    assert!(names.contains(&"frequency_penalty".to_owned()));
    assert!(names.contains(&"reasoning_effort".to_owned()));
}

#[test]
fn group_info_lists_parameters_for_a_mapped_deployment() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(MAPPED_CONFIG)
    .expect("the mapped config loads");
    let router = Arc::new(router_from_config(&config, false));
    let deployment = source::deployment_model_info(&router, "mapped-id", "gpt-4o-mini").unwrap();
    assert!(matches!(
        deployment.get("input_cost_per_token"),
        Some(Json::Number(_))
    ));
    let info = source::model_group_info(&router, "mapped")
        .expect("the group info read succeeds")
        .expect("the group resolves");
    let names = info
        .supported_openai_params
        .expect("the mapped deployment row lists parameters");
    assert!(names.contains(&"frequency_penalty".to_owned()));
}

#[test]
fn handle_starts_empty_and_stores_the_installed_router() {
    let handle = RouterHandle::new(None);
    assert!(handle.get().is_none());
    let config = load_config();
    assert!(handle.install(router_from_config(&config, true)));
    let held = handle.get().expect("the installed router is held");
    assert!(Arc::ptr_eq(&handle.cost_store(), &held.lookup.model_cost));
    assert!(held.cache_responses.load(Ordering::SeqCst));
}

#[test]
fn installation_catches_a_swap_during_construction() {
    let handle = RouterHandle::new(None);
    let store = handle.cost_store();
    let parts = RouterParts::from_config(&load_config(), false, RouterConstruction::default());
    let router =
        ProxyRouter::build_over(parts, Arc::clone(&store), RouterMetadata::CostMapOnly).unwrap();
    let router_costs = router.cost_map_snapshot();
    assert!(router_costs.entries.contains_key("gpt-4o-mini"));
    store.store(Arc::new(CatalogSnapshot::default()));
    assert!(handle.install(router));
    let installed = handle.get().unwrap();
    assert!(Arc::ptr_eq(&handle.cost_store(), &store));
    let installed_costs = installed.cost_map_snapshot();
    assert!(!installed_costs.entries.contains_key("gpt-4o-mini"));
}

#[test]
fn handle_refuses_a_second_router() {
    let config = load_config();
    let handle = RouterHandle::new(Some(router_from_config(&config, false)));
    let first = handle.get().expect("the first router is held");
    assert!(Arc::ptr_eq(&handle.cost_store(), &first.lookup.model_cost));
    assert!(!handle.install(router_from_config(&config, true)));
    let kept = handle.get().expect("the first router stays held");
    assert!(Arc::ptr_eq(&first, &kept));
    assert!(!kept.cache_responses.load(Ordering::SeqCst));
}

#[tokio::test]
async fn registrations_reach_the_installed_router() {
    let store = Arc::new(CatalogStore::default());
    let handle = Arc::new(RouterHandle::from(Arc::clone(&store)));
    let settings = catalog_source::Settings {
        local: true,
        url: String::new(),
    };
    let service = catalog_service(
        &settings,
        RouterRegistrations {
            router: Arc::clone(&handle),
        },
    );
    assert!(Arc::ptr_eq(&service.current, &store));
    let fetch = HttpFetch::new(ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let reload = sources::catalog_source(service, Arc::new(fetch)).unwrap();
    let empty = reload.refetch_cost_map().await;
    assert!(matches!(empty, ReloadOutcome::Reloaded(_)));
    assert!(handle.get().is_none());
    store.store(Arc::new(CatalogSnapshot::default()));
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let config = loader.load("{}").unwrap();
    let result = handle.install_from_config(&config, false, RouterConstruction::default());
    assert!(result.unwrap());
    let installed = handle.get().unwrap();
    assert!(Arc::ptr_eq(&installed.lookup.model_cost, &store));
    assert!(installed.model_info("gpt-4o", None).is_none());
    let sync = handle.reconcile_lock.lock().await;
    let mut pending = reload.refetch_cost_map();
    assert!(pending.as_mut().now_or_never().is_none());
    assert!(store.load().cost_map.entries.is_empty());
    drop(sync);
    let outcome = pending.await;
    assert!(matches!(outcome, ReloadOutcome::Reloaded(_)));
    let info = installed.model_info("gpt-4o", None).unwrap();
    assert!(matches!(info["input_cost_per_token"], Json::Number(_)));
    reject_failed_replay(handle, &reload).await;
}

async fn reject_failed_replay(handle: Arc<RouterHandle>, reload: &dyn sources::ModelCostMapSource) {
    let router = handle.get().unwrap();
    let previous = router.lookup.model_cost.load();
    let prices = router.cost_map_snapshot();
    let invalid = JsonObject::from_iter([("litellm_provider".to_owned(), Json::Bool(false))]);
    router
        .registry
        .lock()
        .unwrap()
        .runtime_registered
        .insert("bad".to_owned(), invalid);
    let callback = RouterRegistrations { router: handle };
    let failure = callback.reapply(&previous).unwrap_err();
    let AdoptionFailure::Replay { source } = failure else {
        panic!("missing replay error")
    };
    assert!(matches!(
        source.downcast_ref::<ProxyRouterError>(),
        Some(ProxyRouterError::Construction(_))
    ));
    let outcome = reload.refetch_cost_map().await;
    assert!(matches!(outcome, ReloadOutcome::Unavailable(_)));
    assert!(Arc::ptr_eq(&previous, &router.lookup.model_cost.load()));
    assert!(Arc::ptr_eq(&prices, &router.cost_map_snapshot()));
}
