#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::ConfigLoader;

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
