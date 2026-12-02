#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use uuid::Uuid;

use super::handle::RouterHandle;
use super::router::ProxyRouter;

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
    let parts = RouterParts::from_config(config, cache_enabled);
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

#[test]
fn handle_starts_empty_and_stores_the_installed_router() {
    let handle = RouterHandle::new(None);
    assert!(handle.get().is_none());
    let config = load_config();
    assert!(handle.install(router_from_config(&config, true)));
    let held = handle.get().expect("the installed router is held");
    assert!(held.cache_responses.load(Ordering::SeqCst));
}

#[test]
fn handle_refuses_a_second_router() {
    let config = load_config();
    let handle = RouterHandle::new(Some(router_from_config(&config, false)));
    let first = handle.get().expect("the first router is held");
    assert!(!handle.install(router_from_config(&config, true)));
    let kept = handle.get().expect("the first router stays held");
    assert!(Arc::ptr_eq(&first, &kept));
    assert!(!kept.cache_responses.load(Ordering::SeqCst));
}
