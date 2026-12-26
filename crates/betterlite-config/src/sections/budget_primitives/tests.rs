#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use super::parse_throttle_pct;
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::settings::JsonValue;

fn lookup(variable: Option<(&str, &str)>) -> BTreeMap<String, String> {
    variable
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn parse_stored(raw: &str, variable: Option<(&str, &str)>) -> Result<Option<f64>, ConfigError> {
    parse_throttle_pct(&stored_row(raw), &lookup(variable))
}

// the stored row as the database hands it back, parsed outside the Result helper so a bad fixture fails loudly
fn stored_row(raw: &str) -> JsonValue {
    serde_json::from_str(raw).unwrap()
}

fn load_file(raw: &str, variable: Option<(&str, &str)>) -> Option<f64> {
    ConfigLoader {
        lookup: lookup(variable),
    }
    .load(&format!(
        "litellm_settings:\n  budget_exceeded_throttle_percentage: {raw}\n"
    ))
    .unwrap()
    .sections
    .budget_primitives
    .throttle_pct
}

// a stored row reads like the config file: a flag or plain text turns throttling off, as LiteLLM's type check does
#[rstest]
#[case::fraction("0.5", None, Some(0.5_f64))]
#[case::integer("1", None, Some(1.0_f64))]
#[case::flag("true", None, None)]
#[case::plain_text(r#""half""#, None, None)]
#[case::reference(
    r#""os.environ/THROTTLE""#,
    Some(("THROTTLE", "0.25")),
    Some(0.25_f64)
)]
#[case::empty_reference(r#""os.environ/THROTTLE""#, Some(("THROTTLE", "")), None)]
fn stored_throttle_matches_the_file(
    #[case] raw: &str,
    #[case] variable: Option<(&str, &str)>,
    #[case] expected: Option<f64>,
) {
    assert_eq!(parse_stored(raw, variable).unwrap(), expected);
    assert_eq!(load_file(raw, variable), expected);
}

#[rstest]
#[case::list("[0.5]")]
#[case::object(r#"{"pct": 0.5}"#)]
fn stored_throttle_of_another_type_is_refused(#[case] raw: &str) {
    let error = parse_stored(raw, None).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidScalar { .. }),
        "{error}"
    );
}

#[test]
fn stored_throttle_reference_needs_the_variable() {
    let error = parse_stored(r#""os.environ/THROTTLE""#, None).unwrap_err();
    assert!(
        matches!(error, ConfigError::MissingEnvironment { .. }),
        "{error}"
    );
}
