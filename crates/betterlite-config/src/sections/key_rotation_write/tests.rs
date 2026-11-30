#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::{DEFAULT_GENERATED_KEY_LENGTH, DEFAULT_MINIMUM_KEY_LENGTH, Settings};

fn load(environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load("")?;
    Ok(config.sections.key_rotation_write)
}

#[rstest]
#[case::absent(
    &[],
    DEFAULT_MINIMUM_KEY_LENGTH,
    DEFAULT_GENERATED_KEY_LENGTH
)]
#[case::configured(
    &[
        ("MINIMUM_CUSTOM_KEY_LENGTH", "32"),
        ("LENGTH_OF_LITELLM_GENERATED_KEY", "8")
    ],
    32,
    8
)]
#[case::empty_is_unset(
    &[
        ("MINIMUM_CUSTOM_KEY_LENGTH", ""),
        ("LENGTH_OF_LITELLM_GENERATED_KEY", "")
    ],
    16,
    16
)]
#[case::spaces_trimmed(
    &[
        ("MINIMUM_CUSTOM_KEY_LENGTH", " 32 "),
        ("LENGTH_OF_LITELLM_GENERATED_KEY", " 8 ")
    ],
    32,
    8
)]
fn key_length_defaults_and_overrides(
    #[case] environment: &[(&str, &str)],
    #[case] minimum: i64,
    #[case] generated: i64,
) {
    let settings = load(environment).expect("the key rotation lengths load");
    assert_eq!(settings.minimum_custom_key_length, minimum);
    assert_eq!(settings.generated_key_length, generated);
}

#[rstest]
#[case::minimum_text("MINIMUM_CUSTOM_KEY_LENGTH", "abc")]
#[case::minimum_float("MINIMUM_CUSTOM_KEY_LENGTH", "1.5")]
#[case::generated_text("LENGTH_OF_LITELLM_GENERATED_KEY", "abc")]
#[case::generated_signs("LENGTH_OF_LITELLM_GENERATED_KEY", "--1")]
fn invalid_integer_length_stops_startup(#[case] name: &'static str, #[case] value: &str) {
    let error = load(&[(name, value)]).expect_err("invalid text is a startup error");
    assert!(matches!(error, ConfigError::Environment { .. }));
    assert!(error.to_string().contains(name));
    assert!(!error.to_string().contains(value));
}

#[rstest]
#[case::absent_and_unset(&[], None, "")]
#[case::environment_only(&[("LITELLM_KEY_ROTATION_GRACE_PERIOD", "2d")], None, "2d")]
#[case::request_wins(&[("LITELLM_KEY_ROTATION_GRACE_PERIOD", "2d")], Some("24h"), "24h")]
#[case::empty_request_falls_back(
    &[("LITELLM_KEY_ROTATION_GRACE_PERIOD", "2d")],
    Some(""),
    "2d"
)]
#[case::empty_environment_stays_empty(
    &[("LITELLM_KEY_ROTATION_GRACE_PERIOD", "")],
    None,
    ""
)]
fn grace_request_env_precedence(
    #[case] environment: &[(&str, &str)],
    #[case] request: Option<&str>,
    #[case] expected: &str,
) {
    let settings = load(environment).expect("the grace period loads");
    assert_eq!(settings.grace_period_for(request), expected);
}
