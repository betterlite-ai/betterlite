#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

fn load(environment: &[(&str, &str)]) -> Settings {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load("{}")
        .expect("an empty config should load")
        .sections
        .deployment_construction
}

fn environment_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[rstest]
#[case::production(
    &[("LITELLM_ENVIRONMENT", "production")],
    Some("production"),
    &[("LITELLM_ENVIRONMENT", "production")]
)]
#[case::development(
    &[("LITELLM_ENVIRONMENT", "development")],
    Some("development"),
    &[("LITELLM_ENVIRONMENT", "development")]
)]
#[case::attribution_on(
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")],
    None,
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")]
)]
#[case::attribution_on_padded(
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")],
    None,
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")]
)]
#[case::attribution_off(
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")],
    None,
    &[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")]
)]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ]
)]
#[case::neither_set(&[], None, &[])]
#[case::unrelated_variable(&[("PATH", "/usr/bin")], None, &[])]
fn construction_settings_load_the_flag_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_flag_environment: &[(&str, &str)],
) {
    let settings = load(environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
    assert_eq!(
        settings.flag_environment,
        environment_map(expected_flag_environment)
    );
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load(&[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
    assert_eq!(
        settings.flag_environment,
        environment_map(&[("LITELLM_ENVIRONMENT", "")])
    );
}

#[rstest]
#[case::ptu_count("ptu_count: 10", true)]
#[case::cost_per_ptu_per_hour("cost_per_ptu_per_hour: 1.5", true)]
#[case::ptu_effective_from(r#"ptu_effective_from: "2026-01-01T00:00:00Z""#, true)]
#[case::ptu_effective_to(r#"ptu_effective_to: "2026-06-01T00:00:00Z""#, true)]
#[case::malformed_ptu_count("ptu_count: many", true)]
#[case::null_ptu_count("ptu_count: null", false)]
#[case::unrelated_key("id: dep-1", false)]
fn ptu_model_info_fields_load(#[case] field: &str, #[case] expected_declared: bool) {
    let source = format!(
        "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      {field}\n"
    );
    let settings = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .expect("the PTU model_info field is recognized")
    .sections
    .deployment_construction;
    assert_eq!(settings.environment, None);
    assert_eq!(settings.ptu_declared, expected_declared);
}

#[test]
fn unknown_model_info_keys_stay_unsupported() {
    let source = "model_list:\n  - model_name: ptu\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      ptu_count: 10\n      vendor_field: true\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("the unknown model_info key stays unsupported");
    let ConfigError::Unsupported { paths } = error else {
        panic!("unknown keys are reported as unsupported");
    };
    assert_eq!(paths, ["model_list.0.model_info.vendor_field".to_owned()]);
}
