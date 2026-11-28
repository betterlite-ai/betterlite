#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_common_checks::Settings;

fn load(source: &str) -> Result<Settings, ConfigError> {
    load_with(source, &[])
}

fn load_with(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .auth_common_checks)
}

#[rstest]
#[case::empty("{}")]
#[case::other_settings("general_settings:\n  master_key: sk-test\n")]
#[case::explicit_null(
    "litellm_settings:\n  block_requests_for_models_without_pricing: null\n\
     general_settings:\n  apply_user_budget_to_team_keys: null\n"
)]
fn pricing_default_false(#[case] source: &str) {
    let defaults = Settings::default();
    assert_eq!(load(source).unwrap(), defaults);
    assert!(!defaults.block_requests_for_models_without_pricing);
    assert!(!defaults.blocks_unpriced_requests(true));
    assert!(!defaults.blocks_unpriced_requests(false));
}

#[rstest]
#[case::enabled("true", true)]
#[case::disabled("false", false)]
#[case::null_defaults("null", false)]
fn pricing_enabled_only_on_llm_routes(#[case] written: &str, #[case] enabled: bool) {
    let source =
        format!("litellm_settings:\n  block_requests_for_models_without_pricing: {written}\n");
    let settings = load(&source).unwrap();
    assert_eq!(settings.block_requests_for_models_without_pricing, enabled);
    // the gate the auth composition consults: the flag alone never blocks a route outside the LLM API
    assert_eq!(settings.blocks_unpriced_requests(true), enabled);
    assert!(!settings.blocks_unpriced_requests(false));
}

#[rstest]
#[case::absent("", false)]
#[case::enabled("  apply_user_budget_to_team_keys: true\n", true)]
#[case::disabled("  apply_user_budget_to_team_keys: false\n", false)]
#[case::null_defaults("  apply_user_budget_to_team_keys: null\n", false)]
fn team_user_budget_absent_false_and_true(#[case] general: &str, #[case] enabled: bool) {
    let source = format!("general_settings:\n{general}");
    let settings = load(&source).unwrap();
    assert_eq!(settings.apply_user_budget_to_team_keys, enabled);
    // a team key runs the personal user check only under the explicit true, a personal key always does
    assert_eq!(settings.applies_user_budget_to_team_keys(true), enabled);
    assert!(settings.applies_user_budget_to_team_keys(false));
}

#[rstest]
#[case::pricing_text("litellm_settings:\n  block_requests_for_models_without_pricing: enabled\n")]
#[case::pricing_number("litellm_settings:\n  block_requests_for_models_without_pricing: 1\n")]
#[case::team_user_text("general_settings:\n  apply_user_budget_to_team_keys: \"yes\"\n")]
#[case::team_user_number("general_settings:\n  apply_user_budget_to_team_keys: 0\n")]
fn invalid_boolean_rejected(#[case] source: &str) {
    let error = load(source).unwrap_err();
    // the key is known, so the value is refused rather than reported as an unsupported configuration key
    assert!(!matches!(error, ConfigError::Unsupported { .. }), "{error}");
}

// an os.environ/ reference is read into the declared bool, and an empty value counts as unset
#[rstest]
#[case::enabled("PRICING_BLOCK", "true", Some(true))]
#[case::disabled("PRICING_BLOCK", "0", Some(false))]
#[case::empty_counts_unset("PRICING_BLOCK", "", Some(false))]
#[case::missing("PRICING_BLOCK", None, None)]
fn pricing_environment_reference(
    #[case] name: &str,
    #[case] value: Option<&str>,
    #[case] expected: Option<bool>,
) {
    let source = format!(
        "litellm_settings:\n  block_requests_for_models_without_pricing: os.environ/{name}\n"
    );
    let result = match value {
        Some(text) => load_with(&source, &[(name, text)]),
        None => load(&source),
    };
    match expected {
        Some(flag) => assert_eq!(
            result.unwrap().block_requests_for_models_without_pricing,
            flag
        ),
        None => assert!(matches!(
            result.unwrap_err(),
            ConfigError::MissingEnvironment { .. }
        )),
    }
}

// an environment value that is not a bool names the variable it came from
#[test]
fn environment_text_names_the_variable() {
    let source =
        "general_settings:\n  apply_user_budget_to_team_keys: os.environ/TEAM_USER_BUDGET\n";
    let error = load_with(source, &[("TEAM_USER_BUDGET", "sometimes")]).unwrap_err();
    assert!(error.to_string().contains("TEAM_USER_BUDGET"), "{error}");
}

// the keys belong to their own blocks; the other block reports them as unsupported
#[rstest]
#[case::pricing_in_general(
    "general_settings:\n  block_requests_for_models_without_pricing: true\n"
)]
#[case::team_user_in_litellm("litellm_settings:\n  apply_user_budget_to_team_keys: true\n")]
fn key_in_the_other_block_is_unknown(#[case] source: &str) {
    assert!(matches!(
        load(source).unwrap_err(),
        ConfigError::Unsupported { .. }
    ));
}
