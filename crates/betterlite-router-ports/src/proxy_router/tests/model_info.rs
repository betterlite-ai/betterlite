use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_model_info::metadata::ModelMetadataSource as _;
use futures_util::FutureExt as _;

use super::{load_config, router_from_config};
use crate::proxy_router::model_info::{RouterModelInfoLookup as _, RouterModelMetadata};

// A config entry whose backend model the cost map does not know, registered under its own deployment id.
const REGISTERED_CONFIG: &str = "
model_list:
  - model_name: group-one
    litellm_params:
      model: openai/first-backend
    model_info:
      id: id-first
";

fn parameter_names(info: &JsonObject) -> Vec<&str> {
    match info.get("supported_openai_params") {
        Some(Json::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Json::Text(name) => Some(name.as_str()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    }
}

#[test]
fn mapped_model_lists_parameters() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let info = router
        .model_info("gpt-4o-mini", Some("openai"))
        .expect("the bundled model is mapped");
    assert_eq!(info.get("key"), Some(&Json::Text("gpt-4o-mini".to_owned())));
    let names = parameter_names(&info);
    assert!(names.contains(&"frequency_penalty"));
    assert!(names.contains(&"user"));
    assert!(!names.contains(&"reasoning_effort"));
}

#[test]
fn o_series_parameters() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let info = router
        .model_info("o3-mini", Some("openai"))
        .expect("the bundled o-series model is mapped");
    assert_eq!(info.get("key"), Some(&Json::Text("o3-mini".to_owned())));
    let names = parameter_names(&info);
    assert!(names.contains(&"reasoning_effort"));
    assert!(names.contains(&"tools"));
    assert!(!names.contains(&"frequency_penalty"));
}

#[test]
fn unmapped_model_is_none() {
    let config = load_config();
    let router = router_from_config(&config, false);
    assert!(
        router
            .model_info("definitely-not-a-model-anywhere", None)
            .is_none()
    );
}

#[test]
fn registered_deployment_answers() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(REGISTERED_CONFIG)
    .expect("the registered config loads");
    let router = router_from_config(&config, false);
    let info = router
        .model_info("openai/first-backend", None)
        .expect("the registered deployment is in the router's cost map");
    assert_eq!(
        info.get("key"),
        Some(&Json::Text("openai/first-backend".to_owned()))
    );
    let names = parameter_names(&info);
    assert!(names.contains(&"reasoning_effort"));
    assert!(!names.contains(&"user"));
}

#[test]
fn the_metadata_source_answers_the_router_model_info() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let source = RouterModelMetadata { router: &router };
    let mut keys = ModelCostKeys::default();
    let answer = source
        .get_model_info("gpt-4o-mini", &mut keys)
        .now_or_never()
        .expect("the source reads without waiting")
        .expect("the source is infallible")
        .expect("the bundled model is mapped");
    assert_eq!(
        answer,
        router
            .model_info("gpt-4o-mini", None)
            .expect("the router answers the same record")
    );
}

#[test]
fn other_provider_lists_its_config_s_parameters() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let info = router
        .model_info("claude-sonnet-4-5", Some("anthropic"))
        .expect("the bundled anthropic model is mapped");
    assert_eq!(
        info.get("litellm_provider"),
        Some(&Json::Text("anthropic".to_owned()))
    );
    let names = parameter_names(&info);
    assert!(names.contains(&"cache_control"));
    assert!(!names.contains(&"logit_bias"));
}

#[test]
fn fireworks_ai_overlay_reads_the_bundled_account_entry() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let info = router
        .model_info("llama-v3p1-8b-instruct", Some("fireworks_ai"))
        .expect("the bundled account entry is mapped");
    assert_eq!(
        info.get("supports_function_calling"),
        Some(&Json::Bool(false))
    );
}
