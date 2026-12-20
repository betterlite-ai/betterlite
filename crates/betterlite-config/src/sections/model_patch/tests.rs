#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

// the model_patch section is an alias of the cost adjustments one, so both reads must resolve the same flag
fn load_from(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let sections = ConfigLoader { lookup }
        .load(source)
        .expect("the config loads")
        .sections;
    assert_eq!(
        sections.model_patch.store_model_in_db,
        sections.cost_adjustments.store_model_in_db
    );
    sections.model_patch
}

#[rstest]
#[case::absent("general_settings:\n  database_url: postgres://db\n", false)]
#[case::null_value("general_settings:\n  store_model_in_db: null\n", false)]
#[case::explicit_false("general_settings:\n  store_model_in_db: false\n", false)]
#[case::explicit_true("general_settings:\n  store_model_in_db: true\n", true)]
#[case::empty_document("", false)]
fn storage_default_and_null(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(load_from(source, &[]).store_model_in_db, expected);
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
    assert_eq!(load_from(source, environment).store_model_in_db, expected);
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
    assert_eq!(load_from(source, environment).store_model_in_db, expected);
}

#[test]
fn storage_plain_text_is_not_a_reference() {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  store_model_in_db: enabled\n")
    .unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::InvalidScalar { path, .. } if path.as_str() == "general_settings.store_model_in_db"
    ));
}

// An unset os.environ/ reference is a load error that names the variable and the field, not a null default.
#[test]
fn storage_unset_reference_is_a_load_error() {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  store_model_in_db: os.environ/UNSET_PATCH_STORAGE\n")
    .unwrap_err();
    let ConfigError::MissingEnvironment { variable, path } = error else {
        panic!("expected a missing environment error");
    };
    assert_eq!(
        (variable.as_str(), path.as_str()),
        ("UNSET_PATCH_STORAGE", "general_settings.store_model_in_db")
    );
}
