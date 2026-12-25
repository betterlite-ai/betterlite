#![cfg(test)]

use crate::loader::{ConfigError, ConfigLoader};
use rstest::rstest;
use std::collections::BTreeMap;

const HOURS: &str = "CLI_JWT_EXPIRATION_HOURS";
const LEGACY: &str = "LITELLM_CLI_JWT_EXPIRATION_HOURS";
const DISABLED: &str =
    include_str!("../../../fuzz/corpus/config_yaml/claude-gateway-oauth-disabled");
const ENABLED: &str = include_str!("../../../fuzz/corpus/config_yaml/claude-gateway-oauth-enabled");

#[rstest]
#[case::defaults("{}", &[], Ok((false, false, 24)))]
#[case::gateway("{enable_claude_code_gateway: true}", &[], Ok((true, false, 24)))]
#[case::forwarded("{use_x_forwarded_for: true}", &[], Ok((false, true, 24)))]
#[case::off("{enable_claude_code_gateway: false, use_x_forwarded_for: false}", &[], Ok((false, false, 24)))]
#[case::nulls("{enable_claude_code_gateway: null, use_x_forwarded_for: null}", &[], Ok((false, false, 24)))]
#[case::invalid_gateway("{enable_claude_code_gateway: bad}", &[], Err("invalid_scalar"))]
#[case::invalid_forwarded("{use_x_forwarded_for: bad}", &[], Err("yaml"))]
#[case::hours("{}", &[(HOURS,"0")], Ok((false, false, 0)))]
#[case::legacy("{}", &[(LEGACY,"5")], Ok((false, false, 5)))]
#[case::primary_wins("{}", &[(HOURS,"3"),(LEGACY,"5")], Ok((false, false, 3)))]
#[case::fallback("{}", &[(HOURS,""),(LEGACY,"2")], Ok((false, false, 2)))]
#[case::both_empty("{}", &[(HOURS,""),(LEGACY,"")], Ok((false, false, 24)))]
#[case::invalid_primary("{}", &[(HOURS,"bad"),(LEGACY,"2")], Err("environment"))]
#[case::invalid_legacy("{}", &[(LEGACY,"bad")], Err("environment"))]
fn loads_settings(
    #[case] general: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: Result<(bool, bool, i64), &str>,
) {
    let lookup: BTreeMap<_, _> = environment
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let result = ConfigLoader { lookup }.load(&format!("general_settings: {general}"));
    let actual = result
        .map(|config| {
            (
                config.sections.claude_gateway_policy.enabled,
                config.sections.cli_login_flow.use_x_forwarded_for,
                config.sections.session_token_codec.cli_expiration_hours,
            )
        })
        .map_err(|error| error.category());
    assert_eq!(actual, expected);
}

#[rstest]
#[case::disabled(DISABLED, &[], (false, false, false, 24))]
#[case::enabled(ENABLED, &[(HOURS, "2"), (LEGACY, "3")], (true, true, true, 2))]
fn replays_the_config_yaml_corpus(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: (bool, bool, bool, i64),
) {
    let lookup: BTreeMap<_, _> = environment
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load(source).unwrap();
    assert_eq!(
        (
            config.sections.claude_gateway_policy.enabled,
            config.sections.cli_login_flow.use_x_forwarded_for,
            config.sections.cli_login_flow.complete_uri,
            config.sections.session_token_codec.cli_expiration_hours,
        ),
        expected
    );
}

#[test]
fn only_unknown_key_is_reported() {
    let error = ConfigLoader { lookup: BTreeMap::new() }
        .load("general_settings: {enable_claude_code_gateway: true, use_x_forwarded_for: true, gateway_typo: true}")
        .unwrap_err();
    assert!(
        matches!(error, ConfigError::Unsupported { paths } if paths == ["general_settings.gateway_typo"])
    );
}
