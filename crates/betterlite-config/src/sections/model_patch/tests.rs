#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

// the model_patch section is an alias of the cost adjustments one, so both reads must resolve the same flag
fn load_from(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let sections = ConfigLoader { lookup }.load(source)?.sections;
    assert_eq!(
        sections.model_patch.store_model_in_db,
        sections.cost_adjustments.store_model_in_db
    );
    Ok(sections.model_patch)
}

fn load(source: &str) -> Result<Settings, ConfigError> {
    load_from(source, &[])
}

fn resolved(source: &str, environment: &[(&str, &str)]) -> bool {
    let settings = load_from(source, environment).expect("the config loads");
    settings.store_model_in_db
}

#[rstest]
#[case::absent("general_settings:\n  database_url: postgres://db\n", false)]
#[case::null_value("general_settings:\n  store_model_in_db: null\n", false)]
#[case::explicit_false("general_settings:\n  store_model_in_db: false\n", false)]
#[case::explicit_true("general_settings:\n  store_model_in_db: true\n", true)]
#[case::empty_document("", false)]
fn storage_default_and_null(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(load(source).unwrap().store_model_in_db, expected);
}

#[rstest]
#[case::unset("", &[], false)]
#[case::empty_value("", &[("STORE_MODEL_IN_DB", "")], false)]
#[case::explicit_false("", &[("STORE_MODEL_IN_DB", "false")], false)]
#[case::true_text("", &[("STORE_MODEL_IN_DB", "true")], true)]
#[case::true_upper("", &[("STORE_MODEL_IN_DB", "TRUE")], true)]
#[case::one("", &[("STORE_MODEL_IN_DB", "1")], true)]
#[case::overrides_yaml_false(
    "general_settings:\n  store_model_in_db: false\n",
    &[("STORE_MODEL_IN_DB", "true")],
    true
)]
#[case::reference_to_true(
    "general_settings:\n  store_model_in_db: os.environ/PATCH_STORAGE\n",
    &[("PATCH_STORAGE", "true")],
    true
)]
fn storage_env_enables(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: bool,
) {
    assert_eq!(resolved(source, environment), expected);
}

#[rstest]
#[case::yaml_true_survives_env_false(
    "general_settings:\n  store_model_in_db: true\n",
    &[("STORE_MODEL_IN_DB", "false")],
    true
)]
#[case::both_false(
    "general_settings:\n  store_model_in_db: false\n",
    &[("STORE_MODEL_IN_DB", "false")],
    false
)]
#[case::reference_to_unset_variable(
    "general_settings:\n  store_model_in_db: os.environ/UNSET_PATCH_STORAGE\n",
    &[],
    false
)]
#[case::reference_to_false(
    "general_settings:\n  store_model_in_db: os.environ/PATCH_STORAGE\n",
    &[("PATCH_STORAGE", "false")],
    false
)]
fn storage_env_false_preserves_yaml(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: bool,
) {
    assert_eq!(resolved(source, environment), expected);
}

#[test]
fn storage_plain_text_is_not_a_reference() {
    let error = load("general_settings:\n  store_model_in_db: yes\n").unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::InvalidScalar { path, .. } if path.as_str() == "general_settings.store_model_in_db"
    ));
}
