#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server_management::python_hooks::{HooksError, PythonHooks};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tempfile::TempDir;

use super::{Configured, LegacyProviders, LegacyProvidersError};
use crate::server::chat_setup::chat_executor;

const HANDLERS: &str =
    "class Handler:\n    pass\n\n\nfirst = Handler()\nother = Handler()\nlast = Handler()\n";

fn loaded(source: &str) -> (Config, ChatExecutor) {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(7)).unwrap();
    (config, executor)
}

// a config file beside the handler module, so the hooks import it the way LiteLLM's get_instance_fn does
fn workspace(source: &str) -> (TempDir, PythonHooks) {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.yaml");
    fs::write(&config_path, source).unwrap();
    fs::write(directory.path().join("b10006_handlers.py"), HANDLERS).unwrap();
    (directory, PythonHooks::new(Some(config_path)))
}

#[tokio::test]
async fn the_flags_say_what_each_deployment_set_itself() {
    let source = "model_list:\n  - {model_name: own, litellm_params: {model: gpt-4o, api_base: 'http://own.example/v1', api_key: own-key}, model_info: {id: dep-own}}\n  - {model_name: bare, litellm_params: {model: gpt-4o-mini, api_base: '', api_key: ''}, model_info: {id: dep-bare}}\n";
    let (config, executor) = loaded(source);
    let environment = BTreeMap::new();
    let providers = LegacyProviders::load(
        &config,
        &executor.deployments,
        &environment,
        &PythonHooks::new(None),
    )
    .await
    .unwrap();
    assert!(providers.handlers.is_empty());
    assert_eq!(
        providers.configured.get("dep-own"),
        Some(&Configured {
            base: true,
            key: true
        })
    );
    let mut deployment = executor.deployments[1].clone();
    let bare = providers.inputs(&deployment).unwrap();
    assert!(!bare.base_configured);
    assert!(!bare.key_configured);
    // a deployment the config never named keeps B044's deployment-only values
    "dep-unknown".clone_into(&mut deployment.model_id);
    assert!(providers.inputs(&deployment).is_none());
}

#[tokio::test]
async fn handlers_load_in_config_order_and_the_last_match_serves() {
    let source = "model_list: []\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: b10006_handlers.first}\n    - {provider: other-llm, custom_handler: b10006_handlers.other}\n    - {provider: my-llm, custom_handler: b10006_handlers.last}\n";
    let (directory, hooks) = workspace(source);
    let (config, executor) = loaded(source);
    let environment = BTreeMap::new();
    let providers = LegacyProviders::load(&config, &executor.deployments, &environment, &hooks)
        .await
        .unwrap();
    let names: Vec<&str> = providers
        .handlers
        .iter()
        .map(|(name, _hook)| name.as_str())
        .collect();
    assert_eq!(names, ["my-llm", "other-llm", "my-llm"]);
    assert_eq!(
        providers.handler("my-llm").unwrap().value,
        "b10006_handlers.last"
    );
    assert_eq!(
        providers.handler("other-llm").unwrap().value,
        "b10006_handlers.other"
    );
    assert!(providers.handler("unknown-llm").is_none());
    hooks.shutdown().await;
    drop(directory);
}

#[tokio::test]
async fn a_handler_that_fails_to_import_stops_the_load() {
    let source = "model_list: []\nlitellm_settings:\n  custom_provider_map:\n    - {provider: my-llm, custom_handler: b10006_missing.handler}\n";
    let (directory, hooks) = workspace(source);
    let (config, executor) = loaded(source);
    let environment = BTreeMap::new();
    let loaded_providers =
        LegacyProviders::load(&config, &executor.deployments, &environment, &hooks).await;
    let Err(LegacyProvidersError::Hooks(HooksError::Load { value, .. })) = loaded_providers else {
        panic!("a failed import is the hook loader's error");
    };
    assert_eq!(value, "b10006_missing.handler");
    hooks.shutdown().await;
    drop(directory);
}
