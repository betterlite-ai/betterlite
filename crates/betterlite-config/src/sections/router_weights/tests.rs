#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

#[rstest]
#[case::absent("{}", None)]
#[case::null("{weights: null}", None)]
#[case::empty_env("{weights: os.environ/EMPTY}", None)]
#[case::env("{weights: os.environ/ALL}", Some(0.5_f64))]
#[case::individual("{weights: {g: {a: os.environ/ONE, b: 0}, clear: {}}}", Some(1.0_f64))]
fn configured_weights(#[case] router: &str, #[case] expected: Option<f64>) {
    let lookup = BTreeMap::from([
        ("EMPTY".to_owned(), String::new()),
        ("ALL".to_owned(), r#"{"g":{"a":0.5}}"#.to_owned()),
        ("ONE".to_owned(), "1".to_owned()),
    ]);
    let loader = ConfigLoader { lookup };
    let config = loader.load(&format!("router_settings: {router}")).unwrap();
    let weights = &config.sections.router_weights;
    let actual = weights.as_ref().map(|groups| groups["g"]["a"]);
    assert_eq!(actual, expected);
}

#[rstest]
#[case::zero("{g: {a: 0}}")]
#[case::negative("{g: {a: -1, b: 1}}")]
#[case::boolean("{g: {a: true}}")]
#[case::string("{g: {a: '2'}}")]
#[case::group("{' ': {}}")]
#[case::deployment("{g: {'': 1}}")]
#[case::nonfinite("{g: {a: os.environ/BAD}}")]
#[case::wrong_shape("os.environ/BAD")]
#[case::not_env("'{}'")]
fn invalid_config_weights_drop_with_warning(#[case] weights: &str) {
    let lookup = BTreeMap::from([("BAD".to_owned(), "1e999".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&format!("router_settings: {{weights: {weights}}}"))
        .unwrap();
    assert!(config.sections.router_weights.is_none());
}

#[test]
fn weights_do_not_hide_unknown_router_policy_fields() {
    let lookup = BTreeMap::new();
    let invalid = ConfigLoader { lookup: lookup.clone() }.load(
        "router_settings:\n  weights: {g: {a: 1}}\n  allowed_fails_policy:\n    RetryPolicyAllowedFails: 1",
    );
    let ConfigError::Unsupported { paths } = invalid.unwrap_err() else {
        panic!("expected the unsupported-key error");
    };
    assert_eq!(
        paths,
        ["router_settings.allowed_fails_policy.RetryPolicyAllowedFails"]
    );

    let valid = ConfigLoader { lookup }.load(
        "router_settings:\n  weights: {g: {a: 1}}\n  allowed_fails_policy:\n    RateLimitErrorAllowedFails: 1",
    );
    valid.unwrap();
}
