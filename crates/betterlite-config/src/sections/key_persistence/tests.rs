#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::{DEFAULT_GENERATED_KEY_LENGTH, Settings};

fn load(environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load("")?;
    Ok(config.sections.key_persistence)
}

#[rstest]
#[case::absent(&[], DEFAULT_GENERATED_KEY_LENGTH)]
#[case::configured(&[("LENGTH_OF_LITELLM_GENERATED_KEY", "32")], 32)]
#[case::empty_is_unset(&[("LENGTH_OF_LITELLM_GENERATED_KEY", "")], DEFAULT_GENERATED_KEY_LENGTH)]
#[case::surrounding_spaces_trimmed(&[("LENGTH_OF_LITELLM_GENERATED_KEY", " 24 ")], 24)]
#[case::zero_kept(&[("LENGTH_OF_LITELLM_GENERATED_KEY", "0")], 0)]
fn length_default_and_override(#[case] environment: &[(&str, &str)], #[case] expected: usize) {
    let settings = load(environment).expect("the generated key length loads");
    assert_eq!(settings.generated_key_length, expected);
    assert!(!settings.disable_key_name);
}

#[rstest]
#[case::text("abc")]
#[case::float("1.5")]
#[case::negative("-3")]
#[case::huge("999999999999999999999999999999999999999999999")]
fn bad_length_stops_startup(#[case] value: &str) {
    let error = load(&[("LENGTH_OF_LITELLM_GENERATED_KEY", value)])
        .expect_err("invalid text is a startup error");
    assert!(matches!(error, ConfigError::Environment { .. }));
    assert!(
        error
            .to_string()
            .contains("LENGTH_OF_LITELLM_GENERATED_KEY")
    );
    assert!(!error.to_string().contains(value));
}

#[rstest]
#[case::true_text("true", true)]
#[case::upper_case("TRUE", true)]
#[case::padded(" true ", true)]
#[case::false_text("false", false)]
#[case::upper_false("FALSE", false)]
#[case::one("1", false)]
#[case::zero("0", false)]
#[case::yes("yes", false)]
#[case::on("on", false)]
#[case::word("maybe", false)]
#[case::number("2", false)]
#[case::empty_is_unset("", false)]
fn disable_key_name_requires_boolean_true(#[case] value: &str, #[case] expected: bool) {
    let settings = load(&[("DISABLE_KEY_NAME", value)]).expect("a set variable loads");
    assert_eq!(settings.disable_key_name, expected);
    assert_eq!(settings.generated_key_length, DEFAULT_GENERATED_KEY_LENGTH);
}

#[test]
fn disable_key_name_absent_is_false() {
    let settings = load(&[]).expect("no variable loads the default");
    assert!(!settings.disable_key_name);
}
