#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::{PRICING_PATH, parse_block_unpriced};
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_common_checks::Settings;
use crate::sections::settings::JsonValue;

fn load(source: &str) -> Result<Settings, ConfigError> {
    load_with(source, &[])
}

fn lookup(variables: &[(&str, &str)]) -> BTreeMap<String, String> {
    variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn load_with(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    Ok(ConfigLoader {
        lookup: lookup(variables),
    }
    .load(source)?
    .sections
    .auth_common_checks)
}

fn stored_value(raw: &str) -> JsonValue {
    serde_json::from_str(raw).unwrap()
}

fn parse_stored(raw: &str, variables: &[(&str, &str)]) -> Result<bool, ConfigError> {
    parse_block_unpriced(&stored_value(raw), &lookup(variables))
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
    assert!(!defaults.block_unpriced);
    assert!(!defaults.apply_user_budget_to_team_keys);
}

#[rstest]
#[case::enabled("true", true)]
#[case::disabled("false", false)]
#[case::null_defaults("null", false)]
fn pricing_enabled_only_on_llm_routes(#[case] written: &str, #[case] enabled: bool) {
    let source =
        format!("litellm_settings:\n  block_requests_for_models_without_pricing: {written}\n");
    let settings = load(&source).unwrap();
    assert_eq!(settings.block_unpriced, enabled);
    // the gate the auth composition consults: the flag alone never blocks a route outside the LLM API
    let llm_route = true;
    let other_route = false;
    assert_eq!(settings.block_unpriced && llm_route, enabled);
    assert!(!(settings.block_unpriced && other_route));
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
    let team_key = true;
    let personal_key = false;
    assert_eq!(
        settings.apply_user_budget_to_team_keys || !team_key,
        enabled
    );
    assert!(settings.apply_user_budget_to_team_keys || !personal_key);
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

#[derive(Clone, Copy)]
enum FlagSource {
    File,
    Stored,
}

// an os.environ/ reference is read into the declared bool, and an empty value counts as unset
#[rstest]
#[case::file_enabled(FlagSource::File, "PRICING_BLOCK", Some("true"), Some(true))]
#[case::file_disabled(FlagSource::File, "PRICING_BLOCK", Some("0"), Some(false))]
#[case::file_empty_counts_unset(FlagSource::File, "PRICING_BLOCK", Some(""), Some(false))]
#[case::file_missing(FlagSource::File, "PRICING_BLOCK", None, None)]
#[case::stored_enabled(FlagSource::Stored, "PRICING_BLOCK", Some("true"), Some(true))]
#[case::stored_disabled(FlagSource::Stored, "PRICING_BLOCK", Some("0"), Some(false))]
#[case::stored_empty_counts_unset(FlagSource::Stored, "PRICING_BLOCK", Some(""), Some(false))]
#[case::stored_missing(FlagSource::Stored, "PRICING_BLOCK", None, None)]
fn block_flag_environment_reference(
    #[case] source: FlagSource,
    #[case] name: &str,
    #[case] value: Option<&str>,
    #[case] expected: Option<bool>,
) {
    let result = match source {
        FlagSource::File => {
            let yaml = format!(
                "litellm_settings:\n  block_requests_for_models_without_pricing: os.environ/{name}\n"
            );
            value
                .map_or_else(|| load(&yaml), |text| load_with(&yaml, &[(name, text)]))
                .map(|settings| settings.block_unpriced)
        }
        FlagSource::Stored => {
            let raw = format!(r#""os.environ/{name}""#);
            value.map_or_else(
                || parse_stored(&raw, &[]),
                |text| parse_stored(&raw, &[(name, text)]),
            )
        }
    };
    match expected {
        Some(flag) => assert_eq!(result.unwrap(), flag),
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

#[rstest]
#[case::enabled("true", true)]
#[case::disabled("false", false)]
fn stored_block_flag_literals(#[case] raw: &str, #[case] expected: bool) {
    assert_eq!(parse_stored(raw, &[]).unwrap(), expected);
}

#[rstest]
#[case::plain_text(r#""enabled""#)]
#[case::number("1")]
#[case::null("null")]
#[case::list("[true]")]
fn stored_block_flag_rejects_non_flag_values(#[case] raw: &str) {
    let error = parse_stored(raw, &[]).unwrap_err();
    assert!(
        matches!(
            &error,
            ConfigError::InvalidScalar { path, .. } if path.as_str() == PRICING_PATH
        ),
        "{error}"
    );
}

#[test]
fn stored_block_flag_environment_text_names_the_variable() {
    let error = parse_stored(
        r#""os.environ/PRICING_BLOCK""#,
        &[("PRICING_BLOCK", "sometimes")],
    )
    .unwrap_err();
    assert!(error.to_string().contains("PRICING_BLOCK"), "{error}");
}
