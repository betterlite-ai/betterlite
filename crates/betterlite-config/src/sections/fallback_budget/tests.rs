#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::types::Config;

use super::Settings;

fn load(source: &str) -> Result<Config, ConfigError> {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
}

#[rstest]
#[case::empty("{}")]
#[case::empty_general_settings("general_settings: {}")]
#[case::unrelated_setting("general_settings: {master_key: sk}")]
#[case::null("general_settings: {enforce_fallback_budget: null}")]
#[case::explicit_true("general_settings: {enforce_fallback_budget: true}")]
fn fallback_budget_default_true(#[case] source: &str) {
    let settings = load(source)
        .expect("the config loads")
        .sections
        .fallback_budget;
    assert!(settings.enforce_fallback_budget, "{source}");
}

#[test]
fn fallback_budget_disabled() {
    let settings = load("general_settings: {enforce_fallback_budget: false}")
        .expect("the config loads")
        .sections
        .fallback_budget;
    assert!(!settings.enforce_fallback_budget);
}

#[test]
fn fallback_budget_settings_default_enforces() {
    assert!(Settings::default().enforce_fallback_budget);
}

#[rstest]
#[case::wrong_type_list("general_settings: {enforce_fallback_budget: []}")]
#[case::quoted_string("general_settings: {enforce_fallback_budget: \"true\"}")]
#[case::number("general_settings: {enforce_fallback_budget: 1}")]
fn invalid_fallback_budget_bool(#[case] source: &str) {
    let error = load(source).expect_err("a value that is not a boolean is rejected");
    assert!(
        error.to_string().contains("enforce_fallback_budget"),
        "{error}"
    );
}
