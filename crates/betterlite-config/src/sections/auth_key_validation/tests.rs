#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use rust_decimal::Decimal;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_key_validation::Settings;

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .auth_key_validation)
}

fn amount(text: &str) -> Decimal {
    text.parse().unwrap()
}

#[test]
fn max_budget_defaults_zero() {
    let absent = load("litellm_settings: {}", &[]).expect("an empty section loads");
    assert_eq!(absent, Settings::default());
    assert_eq!(absent.max_budget, Decimal::ZERO);
    let unset = load("model_list: []", &[]).expect("a config without the key loads");
    assert_eq!(unset.max_budget, Decimal::ZERO);
}

#[test]
fn positive_global_budget_triggers_read() {
    let source = "\
litellm_settings:
  max_budget: os.environ/PROXY_MAX_BUDGET";
    let loaded = load(source, &[("PROXY_MAX_BUDGET", "250.50")])
        .expect("the environment resolves the ceiling");
    assert_eq!(loaded.max_budget, amount("250.50"));
    assert!(loaded.max_budget > Decimal::ZERO);
    let literal =
        load("litellm_settings:\n  max_budget: 100.0", &[]).expect("a literal ceiling loads");
    assert_eq!(literal.max_budget, amount("100.0"));
    assert!(literal.max_budget > Decimal::ZERO);
}

// the spend read gates on `max_budget > 0`, so zero and every negative value skip it
#[rstest]
#[case::zero("0")]
#[case::zero_float("0.0")]
#[case::negative("-5")]
#[case::nan("\"NaN\"")]
fn nonpositive_global_budget_skips_read(#[case] value: &str) {
    let source = format!("litellm_settings:\n  max_budget: {value}");
    let loaded = load(&source, &[]).expect("a non-positive ceiling still loads");
    let expected = if value == "-5" {
        Decimal::new(-5, 0)
    } else {
        Decimal::ZERO
    };
    assert_eq!(loaded.max_budget, expected, "{value}");
    let enabled = loaded.max_budget > Decimal::ZERO;
    assert!(!enabled, "{value}");
}

#[rstest]
#[case::text("not-a-number")]
#[case::boolean("true")]
#[case::out_of_range("1.0e29")]
fn invalid_budget_rejected(#[case] value: &str) {
    let source = format!("litellm_settings:\n  max_budget: {value}");
    let error = load(&source, &[]).expect_err("an invalid ceiling is refused");
    assert!(
        error.to_string().contains("litellm_settings.max_budget"),
        "{value}: {error}"
    );
    assert_eq!(error.category(), "invalid_scalar", "{value}");
}

#[rstest]
#[case::root("public_routes: ['/api/*']", "public_routes")]
#[case::general(
    "general_settings: {public_routez: ['/v1/models']}",
    "general_settings.public_routez"
)]
#[case::budget(
    "litellm_settings: {max_budget_typo: 5}",
    "litellm_settings.max_budget_typo"
)]
fn shared_budget_decoder_preserves_unknown_keys(#[case] source: &str, #[case] path: &str) {
    let error = load(source, &[]).unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("the loader must reject unsupported keys");
    };
    assert_eq!(paths, vec![path.to_owned()]);
}
