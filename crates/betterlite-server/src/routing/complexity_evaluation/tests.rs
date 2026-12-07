#![cfg(test)]

use betterlite_router::complexity_evaluation::presets::AutoRouterPreset;
use rstest::rstest;

use super::{PresetValidationError, validate_preset, validated_presets};

fn preset(raw: &str) -> AutoRouterPreset {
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
