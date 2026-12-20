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
#[case::production(&[("LITELLM_ENVIRONMENT", "production")], Some("production"), None)]
#[case::development(&[("LITELLM_ENVIRONMENT", "development")], Some("development"), None)]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true")], None, Some("true"))]
#[case::attribution_padded(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, Some(" TRUE "))]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, Some("false"))]
#[case::both_set(
    &[
        ("LITELLM_ENVIRONMENT", "staging"),
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "True"),
    ],
    Some("staging"),
    Some("True")
)]
#[case::neither_set(&[], None, None)]
fn construction_settings_load_from_the_environment(
    #[case] environment: &[(&str, &str)],
    #[case] expected_environment: Option<&str>,
    #[case] expected_flag: Option<&str>,
) {
    let settings = load(environment);
    assert_eq!(settings.environment.as_deref(), expected_environment);
    assert_eq!(
        settings
            .flag_environment
            .get("LITELLM_ENABLE_PTU_COST_ATTRIBUTION")
            .map(String::as_str),
        expected_flag
    );
    assert_eq!(
        settings
            .flag_environment
            .get("LITELLM_ENVIRONMENT")
            .map(String::as_str),
        expected_environment
    );
}

#[test]
fn the_flag_environment_keeps_only_the_names_the_router_reads() {
    let settings = load(&[
        ("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "true"),
        ("OPENAI_API_KEY", "sk-test"),
    ]);
    assert_eq!(
        settings.flag_environment,
        BTreeMap::from([(
            "LITELLM_ENABLE_PTU_COST_ATTRIBUTION".to_owned(),
            "true".to_owned()
        )])
    );
}

#[rstest]
#[case::attribution_on(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", " TRUE ")], None, true)]
#[case::attribution_off(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "false")], None, false)]
#[case::unknown_text(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "yes")], None, false)]
#[case::empty_value(&[("LITELLM_ENABLE_PTU_COST_ATTRIBUTION", "")], None, false)]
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
}

#[test]
fn the_environment_name_is_kept_as_given() {
    let settings = load(&[("LITELLM_ENVIRONMENT", "")]);
    assert_eq!(settings.environment.as_deref(), Some(""));
}
