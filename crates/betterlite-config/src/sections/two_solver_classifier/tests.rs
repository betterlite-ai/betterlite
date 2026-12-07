#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::two_solver_classifier::{
    Calibration, Config, ProbabilityCalibration, ResponseFormat, Settings,
};

const PREFIX: &str = "model_list:\n  - model_name: router\n    litellm_params:\n      complexity_router_config:\n        llm_v2_config:\n";

fn load(environment: &[(&str, &str)], body: &str) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(&format!("{PREFIX}{body}"))
        .map(|config| config.sections.two_solver_classifier)
}

fn configure(body: &str) -> Config {
    load(&[], body)
        .unwrap()
        .deployments
        .first()
        .unwrap()
        .clone()
        .unwrap()
}

fn number(text: &str) -> f64 {
    text.parse().unwrap()
}

#[test]
fn a_deployment_without_llm_v2_config_is_unconfigured() {
    let settings = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list:\n  - model_name: router\n")
    .unwrap()
    .sections
    .two_solver_classifier;
    assert_eq!(settings.deployments, vec![None]);
    let empty = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap()
    .sections
    .two_solver_classifier;
    assert!(empty.deployments.is_empty());
}

#[test]
fn declaration_defaults_fill_every_unset_field() {
    let config = configure("          max_quality_gap: 0.25\n");
    assert_eq!(config.efficient_tier, "SIMPLE");
    assert_eq!(config.capable_tier, "REASONING");
    assert_eq!(config.max_output_tokens, 1024);
    assert_eq!(config.response_format, ResponseFormat::JsonSchema);
    assert_eq!(config.max_quality_gap.to_bits(), 0.25_f64.to_bits());
    assert_eq!(config.efficient_profile, None);
    assert_eq!(config.capable_profile, None);
    assert_eq!(config.harness, None);
    assert_eq!(config.efficient_profile_preset, None);
    assert_eq!(config.capable_profile_preset, None);
    assert_eq!(config.harness_preset, None);
    assert_eq!(config.calibration, None);
}

#[test]
fn every_declared_field_loads_with_its_configured_value() {
    let config = configure(
        "          efficient_tier: MEDIUM\n          capable_tier: COMPLEX\n          efficient_profile: efficient text\n          capable_profile: capable text\n          harness: harness text\n          max_quality_gap: 0.4\n          max_output_tokens: 2048\n          response_format: json_object\n          calibration:\n            version: v2\n            prompt_version: llm-v2-1\n            efficient:\n              slope: 1.5\n              intercept: -0.25\n            capable:\n              slope: 0.5\n              intercept: 0.75\n",
    );
    assert_eq!(config.efficient_tier, "MEDIUM");
    assert_eq!(config.capable_tier, "COMPLEX");
    assert_eq!(config.efficient_profile.as_deref(), Some("efficient text"));
    assert_eq!(config.capable_profile.as_deref(), Some("capable text"));
    assert_eq!(config.harness.as_deref(), Some("harness text"));
    assert_eq!(config.max_quality_gap.to_bits(), 0.4_f64.to_bits());
    assert_eq!(config.max_output_tokens, 2048);
    assert_eq!(config.response_format, ResponseFormat::JsonObject);
    assert_eq!(
        config.calibration,
        Some(Calibration {
            version: "v2".to_owned(),
            prompt_version: "llm-v2-1".to_owned(),
            efficient: ProbabilityCalibration {
                slope: 1.5,
                intercept: number("-0.25"),
            },
            capable: ProbabilityCalibration {
                slope: 0.5,
                intercept: 0.75,
            },
        })
    );
}

#[test]
fn preset_ids_load_alongside_unset_profile_texts() {
    let config = configure(
        "          max_quality_gap: 0.1\n          efficient_profile_preset: fast\n          capable_profile_preset: deep\n          harness_preset: agent\n",
    );
    assert_eq!(config.efficient_profile, None);
    assert_eq!(config.efficient_profile_preset.as_deref(), Some("fast"));
    assert_eq!(config.capable_profile_preset.as_deref(), Some("deep"));
    assert_eq!(config.harness_preset.as_deref(), Some("agent"));
}

#[test]
fn environment_references_resolve_once_at_load() {
    let config = load(
        &[
            ("TIER", "MEDIUM"),
            ("GAP", "0.35"),
            ("TOKENS", "4096"),
            ("PROFILE", "environment profile"),
            ("SLOPE", "1.25"),
        ],
        "          efficient_tier: os.environ/TIER\n          efficient_profile: os.environ/PROFILE\n          max_quality_gap: os.environ/GAP\n          max_output_tokens: os.environ/TOKENS\n          calibration:\n            version: v1\n            prompt_version: llm-v2-1\n            efficient:\n              slope: os.environ/SLOPE\n              intercept: 0.5\n            capable:\n              slope: 1\n              intercept: 0\n",
    )
    .unwrap()
    .deployments
    .first()
    .unwrap()
    .clone()
    .unwrap();
    assert_eq!(config.efficient_tier, "MEDIUM");
    assert_eq!(
        config.efficient_profile.as_deref(),
        Some("environment profile")
    );
    assert_eq!(config.max_quality_gap.to_bits(), 0.35_f64.to_bits());
    assert_eq!(config.max_output_tokens, 4096);
    let calibration = config.calibration.unwrap();
    assert_eq!(calibration.efficient.slope.to_bits(), 1.25_f64.to_bits());
}

#[test]
fn an_empty_environment_value_counts_as_unset() {
    let config = load(
        &[("EMPTY", ""), ("SPACES", "   ")],
        "          efficient_tier: os.environ/EMPTY\n          efficient_profile: os.environ/SPACES\n          max_quality_gap: 0.1\n",
    )
    .unwrap()
    .deployments
    .first()
    .unwrap()
    .clone()
    .unwrap();
    assert_eq!(config.efficient_tier, "SIMPLE");
    assert_eq!(config.efficient_profile, None);
}

#[test]
fn a_literal_whitespace_profile_stays_as_written() {
    let config =
        configure("          efficient_profile: \"   \"\n          max_quality_gap: 0.1\n");
    assert_eq!(config.efficient_profile.as_deref(), Some("   "));
}

#[test]
fn a_missing_environment_reference_names_the_variable_and_path() {
    let error = load(&[], "          max_quality_gap: os.environ/GAP\n").unwrap_err();
    let ConfigError::MissingEnvironment { variable, path } = error else {
        panic!("a missing variable is an environment error, got {error:?}");
    };
    assert_eq!(variable, "GAP");
    assert!(path.ends_with("llm_v2_config.max_quality_gap"));
}

#[test]
fn a_required_number_cannot_borrow_an_empty_environment_value() {
    let error = load(
        &[("GAP", "")],
        "          max_quality_gap: os.environ/GAP\n",
    )
    .unwrap_err();
    let ConfigError::InvalidScalar { path, value } = error else {
        panic!("an empty required number is an invalid scalar, got {error:?}");
    };
    assert!(path.ends_with("llm_v2_config.max_quality_gap"));
    assert!(!value);
}

#[rstest]
#[case::float("          max_quality_gap: wide\n", "max_quality_gap")]
#[case::integer(
    "          max_quality_gap: 0.1\n          max_output_tokens: many\n",
    "max_output_tokens"
)]
fn an_unparsable_number_is_a_typed_load_error(#[case] body: &str, #[case] field: &str) {
    let error = load(&[], body).unwrap_err();
    let (ConfigError::InvalidFloat { path, .. } | ConfigError::InvalidInteger { path, .. }) =
        &error
    else {
        panic!("expected a number error, got {error:?}");
    };
    assert!(path.ends_with(field));
}

#[test]
fn a_boolean_where_a_number_belongs_is_an_invalid_scalar() {
    let error = load(&[], "          max_quality_gap: true\n").unwrap_err();
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { value: true, .. }
    ));
}

#[test]
fn calibration_values_are_required_when_calibration_is_present() {
    let error = load(
        &[],
        "          max_quality_gap: 0.1\n          calibration:\n            prompt_version: llm-v2-1\n            efficient:\n              slope: 1\n              intercept: 0\n            capable:\n              slope: 1\n              intercept: 0\n",
    )
    .unwrap_err();
    assert!(matches!(error, ConfigError::Yaml { .. }));
}

// sibling sections keep extra keys under complexity_router_config, so the loader can't flag this one; LLMV2Config forbids extras
#[rstest]
#[case::config_key(
    "          max_quality_gap: 0.1\n          calibration_mode: ordinal\n",
    "calibration_mode"
)]
#[case::calibration_key(
    "          max_quality_gap: 0.1\n          calibration:\n            version: v2\n            prompt_version: llm-v2-1\n            efficient:\n              slope: 1\n              intercept: 0\n              offset: 1\n            capable:\n              slope: 1\n              intercept: 0\n",
    "offset"
)]
fn an_unknown_llm_v2_key_is_refused(#[case] body: &str, #[case] field: &str) {
    let error = load(&[], body).unwrap_err();
    let ConfigError::Yaml { source } = error else {
        panic!("an unknown nested key is refused, got {error:?}");
    };
    let message = source.to_string();
    assert!(
        message.contains(&format!("unknown field `{field}`")),
        "the error names the unknown key {field}: {message}"
    );
}

#[test]
fn deployment_configs_stay_index_aligned_with_the_model_list() {
    let source = "model_list:\n  - model_name: first\n    litellm_params:\n      complexity_router_config:\n        llm_v2_config:\n          efficient_tier: MEDIUM\n          max_quality_gap: 0.2\n  - model_name: second\n    litellm_params:\n      model: openai/gpt-4o\n";
    let settings = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .two_solver_classifier;
    assert_eq!(settings.deployments.len(), 2);
    assert_eq!(
        settings
            .deployments
            .first()
            .unwrap()
            .as_ref()
            .unwrap()
            .efficient_tier,
        "MEDIUM"
    );
    assert_eq!(settings.deployments.get(1), Some(&None));
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/two-solver-classifier-*")] path: PathBuf,
) {
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source);
    if name.contains("invalid") {
        let _error = loaded.unwrap_err();
    } else {
        let settings = loaded
            .expect("the valid seed loads")
            .sections
            .two_solver_classifier;
        assert_eq!(settings.deployments.len(), 1);
        assert!(settings.deployments.first().unwrap().is_some());
    }
}
