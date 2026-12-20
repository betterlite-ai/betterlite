#![cfg(test)]

use betterlite_models::model_metadata_resolution::names::ModelCostMap;

use super::fireworks_catalog;

const MAP: &str = r#"{
  "fireworks_ai/accounts/fireworks/models/some-model": {"litellm_provider": "fireworks_ai"},
  "some-model": {"litellm_provider": "fireworks_ai"},
  "other-model": {"litellm_provider": "openai"}
}"#;

fn cost_map() -> ModelCostMap {
    ModelCostMap::parse(MAP.as_bytes()).expect("the fixture cost map parses")
}

#[test]
fn the_fireworks_catalog_holds_the_prefixed_entries_and_the_models_own_key() {
    let catalog = fireworks_catalog(&cost_map(), Some("fireworks_ai"), "some-model");
    assert!(catalog.contains_key("fireworks_ai/accounts/fireworks/models/some-model"));
    assert!(catalog.contains_key("some-model"));
    assert!(!catalog.contains_key("other-model"));
}

#[test]
fn a_catalog_for_another_provider_stays_empty() {
    let map = cost_map();
    assert!(fireworks_catalog(&map, Some("openai"), "some-model").is_empty());
    assert!(fireworks_catalog(&map, None, "some-model").is_empty());
}
