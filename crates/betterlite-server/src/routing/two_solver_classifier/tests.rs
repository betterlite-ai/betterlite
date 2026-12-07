#![cfg(test)]

use betterlite_config::sections::two_solver_classifier as section;
use betterlite_router::fuse_presets::{error::FusePresetsError, get_fuse_presets};
use betterlite_router::two_solver_classifier::config::{
    Calibration, ProbabilityCalibration, PromptVersion, ResponseFormat,
};
use betterlite_router::two_solver_classifier::error::TwoSolverError;

use super::{deployment_configs, router_config};

fn number(text: &str) -> f64 {
    text.parse().unwrap()
}

fn configured() -> section::Config {
    let catalog = get_fuse_presets().unwrap();
    let efficient_profile_preset = catalog.models.first().unwrap().id.clone();
    let capable_profile_preset = catalog.models.last().unwrap().id.clone();
    let harness_preset = catalog.harnesses.first().unwrap().id.clone();
    section::Config {
        efficient_tier: "SIMPLE".to_owned(),
        capable_tier: "REASONING".to_owned(),
        efficient_profile: Some("efficient profile".to_owned()),
        capable_profile: Some("capable profile".to_owned()),
        harness: Some("harness profile".to_owned()),
        efficient_profile_preset: Some(efficient_profile_preset),
        capable_profile_preset: Some(capable_profile_preset),
        harness_preset: Some(harness_preset),
        max_quality_gap: 0.25_f64,
        max_output_tokens: 512,
        response_format: section::ResponseFormat::JsonObject,
        calibration: Some(section::Calibration {
            version: "held-out-v1".to_owned(),
            prompt_version: "llm-v2-1".to_owned(),
            efficient: section::ProbabilityCalibration {
                slope: 1.5_f64,
                intercept: number("-0.25"),
            },
            capable: section::ProbabilityCalibration {
                slope: 0.5_f64,
                intercept: 0.75_f64,
            },
        }),
    }
}

#[test]
fn every_section_field_reaches_the_router_config() {
    let settings = configured();
    let converted = router_config(&settings).unwrap();
    assert_eq!(
        (
            converted.efficient_tier.as_str(),
            converted.capable_tier.as_str(),
            converted
                .efficient_profile
                .as_ref()
                .map(AsRef::<str>::as_ref),
            converted.capable_profile.as_ref().map(AsRef::<str>::as_ref),
            converted.harness.as_ref().map(AsRef::<str>::as_ref),
        ),
        (
            "SIMPLE",
            "REASONING",
            Some("efficient profile"),
            Some("capable profile"),
            Some("harness profile"),
        )
    );
    assert_eq!(
        (
            &converted.efficient_profile_preset,
            &converted.capable_profile_preset,
            &converted.harness_preset,
        ),
        (
            &settings.efficient_profile_preset,
            &settings.capable_profile_preset,
            &settings.harness_preset,
        )
    );
    assert_eq!(converted.max_quality_gap.to_bits(), 0.25_f64.to_bits());
    assert_eq!(converted.max_output_tokens, 512);
    assert_eq!(converted.response_format, ResponseFormat::JsonObject);
}

#[test]
fn the_calibration_reaches_the_router_config() {
    let converted = router_config(&configured()).unwrap();
    assert_eq!(
        converted.calibration,
        Some(Calibration {
            version: "held-out-v1".to_owned(),
            prompt_version: PromptVersion::LlmV2One,
            efficient: ProbabilityCalibration {
                slope: 1.5_f64,
                intercept: number("-0.25"),
            },
            capable: ProbabilityCalibration {
                slope: 0.5_f64,
                intercept: 0.75_f64,
            },
        })
    );
}

#[test]
fn an_absent_calibration_and_schema_mode_stay_absent() {
    let mut settings = configured();
    settings.calibration = None;
    settings.response_format = section::ResponseFormat::JsonSchema;
    let converted = router_config(&settings).unwrap();
    assert_eq!(converted.calibration, None);
    assert_eq!(converted.response_format, ResponseFormat::JsonSchema);
}

#[test]
fn an_over_long_profile_text_names_the_preset_error() {
    let mut settings = configured();
    settings.efficient_profile = Some("x".repeat(4001));
    let error = router_config(&settings).unwrap_err();
    assert!(matches!(
        error,
        TwoSolverError::FusePresets(FusePresetsError::TextTooLong {
            length: 4001,
            limit: 4000
        })
    ));
}

#[test]
fn an_unresolved_profile_is_refused_rather_than_defaulted() {
    let mut settings = configured();
    settings.efficient_profile = None;
    settings.efficient_profile_preset = Some("no-such-preset".to_owned());
    assert!(matches!(
        router_config(&settings).unwrap_err(),
        TwoSolverError::EfficientProfileUnresolved
    ));
}

#[test]
fn an_unknown_prompt_version_is_refused_with_its_value() {
    let mut settings = configured();
    settings.calibration.as_mut().unwrap().prompt_version = "llm-v2-2".to_owned();
    let error = router_config(&settings).unwrap_err();
    let TwoSolverError::PromptVersion { value } = &error else {
        panic!("wrong result: {error:?}");
    };
    assert_eq!(value, "llm-v2-2");
}

#[test]
fn an_out_of_range_quality_gap_is_refused_with_its_value() {
    let mut settings = configured();
    settings.max_quality_gap = 1.5_f64;
    let error = router_config(&settings).unwrap_err();
    let TwoSolverError::QualityGap { value } = &error else {
        panic!("wrong result: {error:?}");
    };
    assert_eq!(value.to_bits(), 1.5_f64.to_bits());
}

#[test]
fn zero_output_tokens_are_refused() {
    let mut settings = configured();
    settings.max_output_tokens = 0;
    assert!(matches!(
        router_config(&settings).unwrap_err(),
        TwoSolverError::MaxOutputTokens
    ));
}

#[test]
fn deployment_indexes_keep_their_configuration() {
    let settings = section::Settings {
        deployments: vec![Some(configured()), None],
    };
    let converted = deployment_configs(&settings).unwrap();
    assert_eq!(converted.len(), 2);
    assert_eq!(
        converted[0].as_ref().map(|config| config.max_output_tokens),
        Some(512)
    );
    assert_eq!(converted[1], None);
}

#[test]
fn an_invalid_deployment_stops_the_whole_conversion() {
    let mut invalid = configured();
    invalid.capable_profile = None;
    invalid.capable_profile_preset = None;
    let settings = section::Settings {
        deployments: vec![Some(configured()), Some(invalid)],
    };
    assert!(matches!(
        deployment_configs(&settings).unwrap_err(),
        TwoSolverError::CapableProfileUnresolved
    ));
}
