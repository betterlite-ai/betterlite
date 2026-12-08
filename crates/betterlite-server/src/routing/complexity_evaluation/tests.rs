#![cfg(test)]

use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{
    PresetValidationError, config_json, validate_preset, validated_catalog, validated_presets,
};
use crate::public_endpoints::router_presets::catalog::{AutoRouterPresetRecord, PresetCatalog};

fn preset(raw: &str) -> AutoRouterPresetRecord {
    serde_json::from_str(raw).unwrap()
}

#[test]
fn every_bundled_preset_loads_through_the_complexity_config_loader() {
    let presets = validated_presets().unwrap();
    let names: Vec<&str> = presets.keys().map(String::as_str).collect();
    assert_eq!(
        names.as_slice(),
        [
            "1m_context",
            "anthropic_family",
            "gemini_family",
            "lite",
            "openai_family"
        ]
    );
    assert_eq!(presets["lite"].label, "Lite");
    assert_eq!(
        presets["lite"].complexity_router_config.tiers.reasoning,
        ["claude-opus-5-5"]
    );
}

#[test]
fn every_bundled_preset_is_read_as_typed_data() {
    let presets = validated_presets().unwrap();
    let lite = &presets["lite"];
    assert_eq!(lite.label, "Lite");
    assert_eq!(
        lite.complexity_router_config.tiers.simple,
        ["deepseek-v4-flash"]
    );
    assert_eq!(
        lite.complexity_router_config.tiers.medium,
        ["muse-spark-1.3"]
    );
    assert_eq!(lite.complexity_router_config.tiers.complex, ["kimi-k3"]);
    assert_eq!(
        lite.complexity_router_config.tiers.reasoning,
        ["claude-opus-5-5"]
    );
    assert_eq!(
        lite.complexity_router_config.extra["classifier_type"],
        Json::Text("llm".to_owned())
    );
    assert_eq!(
        lite.complexity_router_config.extra["classifier_context_window_size"],
        serde_json::from_str::<Json>("0").unwrap()
    );
    assert!(lite.extra.is_empty());
}

#[test]
fn a_family_preset_keeps_its_passthrough_configuration() {
    let presets = validated_presets().unwrap();
    let family = &presets["1m_context"];
    assert_eq!(
        family.complexity_router_config.extra["classifier_type"],
        Json::Text("heuristic_v2".to_owned())
    );
    assert!(
        family
            .complexity_router_config
            .extra
            .contains_key("tier_model_configs")
    );
}

// the loader reads the tiers the validator renders, so the tiers are compared against their own wire text
#[test]
fn a_preset_config_renders_its_tiers_before_the_passthrough_keys() {
    let presets = validated_presets().unwrap();
    let config = &presets["1m_context"].complexity_router_config;
    let Json::Object(fields) = config_json(config) else {
        panic!("a rendered preset config is a JSON object");
    };
    let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    assert_eq!(
        keys.as_slice(),
        [
            "tiers",
            "tier_model_configs",
            "classifier_type",
            "escalation_keywords",
            "classification_mode",
            "session_affinity",
            "modality_routing",
            "modality_pin_override",
            "deployment_affinity"
        ]
    );
    let expected = serde_json::from_str::<Json>(
        r#"{"SIMPLE":["gpt-6-luna"],"MEDIUM":["gpt-5.6-terra"],"COMPLEX":["gpt-6-sol"],"REASONING":["claude-opus-5-5"]}"#,
    )
    .unwrap();
    assert_eq!(fields["tiers"], expected);
}

#[test]
fn a_catalog_whose_preset_the_loader_rejects_names_that_preset() {
    let raw = r#"{"broken":{"label":"Broken","description":"d","complexity_router_config":{"tiers":{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"]},"classifier_type":"hybrid"}}}"#;
    let catalog: PresetCatalog = serde_json::from_str(raw).unwrap();
    let rejected = validated_catalog(&catalog).unwrap_err();
    let PresetValidationError::Preset { name, .. } = rejected else {
        panic!("expected the loader to reject the preset by name");
    };
    assert_eq!(name, "broken");
}

#[rstest]
#[case::hybrid_without_margin(
    r#"{"label":"Broken","description":"d","complexity_router_config":{"tiers":{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"]},"classifier_type":"hybrid"}}"#,
    "hybrid_boundary_margin"
)]
#[case::margin_without_hybrid(
    r#"{"label":"Broken","description":"d","complexity_router_config":{"tiers":{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"]},"classifier_type":"heuristic","hybrid_boundary_margin":0.5}}"#,
    "hybrid_boundary_margin"
)]
#[case::plan_mode_floor_outside_the_tier_set(
    r#"{"label":"Broken","description":"d","complexity_router_config":{"tiers":{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"]},"plan_mode_min_tier":"NANO"}}"#,
    "NANO"
)]
fn a_preset_the_loader_rejects_names_the_preset_and_the_field(
    #[case] raw: &str,
    #[case] field: &str,
) {
    let message = validate_preset("broken", &preset(raw))
        .unwrap_err()
        .to_string();
    assert!(message.contains("'broken'"));
    assert!(message.contains(field));
}

#[test]
fn a_preset_validation_error_wraps_the_loader_error() {
    let raw = r#"{"label":"Broken","description":"d","complexity_router_config":{"tiers":{"SIMPLE":["a"],"MEDIUM":["b"],"COMPLEX":["c"],"REASONING":["d"]},"classifier_type":"hybrid"}}"#;
    let rejected = validate_preset("broken", &preset(raw)).unwrap_err();
    let PresetValidationError::Preset { name, .. } = rejected else {
        panic!("expected a preset validation error");
    };
    assert_eq!(name, "broken");
}
