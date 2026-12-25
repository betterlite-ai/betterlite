#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;

use super::{RouterConstruction, Settings};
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
#[case::production(&[("LITELLM_ENVIRONMENT", "production")], Some("production"))]
#[case::development(&[("LITELLM_ENVIRONMENT", "development")], Some("development"))]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging")
)]
#[case::neither_set(&[], None)]
fn construction_settings_load_from_the_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
) {
    let settings = load(environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
}

#[rstest]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")], None, true)]
#[case::attribution_on_padded(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, true)]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, false)]
#[case::unknown_text(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "yes")], None, false)]
#[case::empty_value(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "")], None, false)]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    true
)]
#[case::environment_named(&[("LITELLM_ENVIRONMENT", "staging")], Some("staging"), false)]
#[case::neither_set(&[], None, false)]
fn router_construction_reads_the_flag_and_the_environment_name(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_attribution: bool,
) {
    let map: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let construction = RouterConstruction::read(&SecretLookup::environment_only(), &map);
    assert_eq!(construction.environment.as_deref(), expected_environment);
    assert_eq!(construction.ptu_cost_attribution, expected_attribution);
    assert_eq!(construction.variables, map);
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load(&[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
}

#[test]
fn router_construction_debug_never_prints_the_variables() {
    let map = BTreeMap::from([
        ("LITELLM_ENVIRONMENT".to_owned(), "staging".to_owned()),
        (
            "HOSTED_VLLM_API_KEY".to_owned(),
            "sk-vllm-secret".to_owned(),
        ),
    ]);
    let construction = RouterConstruction::read(&SecretLookup::environment_only(), &map);
    let described = format!("{construction:?}");
    assert!(described.starts_with("RouterConstruction {"));
    assert!(described.contains("ptu_cost_attribution: false"));
    assert!(described.contains("\"staging\""));
    assert!(!described.contains("sk-vllm-secret"));
    assert!(!described.contains("HOSTED_VLLM_API_KEY"));
}
