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

#[rstest]
#[case::production(&[("LITELLM_ENVIRONMENT", "production")], Some("production"), false)]
#[case::development(&[("LITELLM_ENVIRONMENT", "development")], Some("development"), false)]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")], None, true)]
#[case::attribution_on_padded(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, true)]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, false)]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    true
)]
#[case::neither_set(&[], None, false)]
fn construction_settings_load_from_the_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_attribution: bool,
) {
    let settings = load(environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
    assert_eq!(settings.ptu_cost_attribution, expected_attribution);
}

#[rstest]
#[case::unknown_text(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "yes")], false)]
#[case::empty_value(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "")], false)]
fn a_flag_value_the_secret_read_cannot_parse_is_off(
    #[case] environment: &[(&str, &str)],
    #[case] expected_attribution: bool,
) {
    let settings = load(environment);
    assert_eq!(settings.ptu_cost_attribution, expected_attribution);
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load(&[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
}
