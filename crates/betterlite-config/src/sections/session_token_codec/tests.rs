#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use rust_decimal::Decimal;

use super::parse_max_ui_session_budget;
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::settings::JsonValue;

fn lookup(variable: Option<(&str, &str)>) -> BTreeMap<String, String> {
    variable
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .collect()
}

fn parse_stored(raw: &str, variable: Option<(&str, &str)>) -> Result<Option<Decimal>, ConfigError> {
    parse_max_ui_session_budget(&stored_row(raw), &lookup(variable))
}

// the stored row as the database hands it back, parsed outside the Result helper so a bad fixture fails loudly
fn stored_row(raw: &str) -> JsonValue {
    serde_json::from_str(raw).unwrap()
}

fn load_file(source: &str, variable: Option<(&str, &str)>) -> Option<Decimal> {
    ConfigLoader {
        lookup: lookup(variable),
    }
    .load(source)
    .unwrap()
    .sections
    .session_token_codec
    .max_ui_session_budget
}

// a stored row reads like the config file: null turns the budget off, a number or a reference sets it
#[rstest]
#[case::decimal("2.25", None, Some(Decimal::new(225, 2)))]
#[case::integer("3", None, Some(Decimal::from(3_i32)))]
#[case::zero("0", None, Some(Decimal::ZERO))]
#[case::null("null", None, None)]
#[case::text_number(r#""4.5""#, None, Some(Decimal::new(45, 1)))]
#[case::reference(
    r#""os.environ/UI_BUDGET""#,
    Some(("UI_BUDGET", "6")),
    Some(Decimal::from(6_i32))
)]
#[case::empty_reference(r#""os.environ/UI_BUDGET""#, Some(("UI_BUDGET", "")), None)]
fn stored_budget_matches_the_file(
    #[case] raw: &str,
    #[case] variable: Option<(&str, &str)>,
    #[case] expected: Option<Decimal>,
) {
    assert_eq!(parse_stored(raw, variable).unwrap(), expected);
    let source = format!("litellm_settings:\n  max_ui_session_budget: {raw}\n");
    assert_eq!(load_file(&source, variable), expected);
}

#[test]
fn file_without_the_key_keeps_one_dollar() {
    assert_eq!(load_file("{}", None), Some(Decimal::ONE));
}

#[rstest]
#[case::flag("true")]
#[case::list("[1]")]
#[case::object(r#"{"usd": 1}"#)]
fn stored_budget_of_another_type_is_refused(#[case] raw: &str) {
    let error = parse_stored(raw, None).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidScalar { .. }),
        "{error}"
    );
}

#[test]
fn stored_budget_reference_needs_the_variable() {
    let error = parse_stored(r#""os.environ/UI_BUDGET""#, None).unwrap_err();
    assert!(
        matches!(error, ConfigError::MissingEnvironment { .. }),
        "{error}"
    );
}
