#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_reporting::safe_proxy_config::ConfigValue;
use rstest::rstest;
use serde_json::Number;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::assistant_keepalive::{PingSetting, Settings};

const KEY: &str = "litellm_settings.sse_keepalive_ping_interval_seconds";

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .assistant_keepalive)
}

fn source(value: &str) -> String {
    format!("litellm_settings:\n  sse_keepalive_ping_interval_seconds: {value}")
}

#[test]
fn an_absent_key_gives_none() {
    let loaded = settings("litellm_settings: {}", &[]).expect("an empty section loads");
    assert_eq!(loaded.sse_keepalive_ping_interval_seconds, None);
}

#[rstest]
#[case::null("null")]
#[case::empty("")]
fn a_null_key_gives_none(#[case] value: &str) {
    let loaded = settings(&source(value), &[]).expect("a null value loads");
    assert_eq!(loaded.sse_keepalive_ping_interval_seconds, None);
}

#[rstest]
#[case::zero("0", 0.0_f64)]
#[case::negative("-1", -1.0_f64)]
#[case::integer("1", 1.0_f64)]
#[case::fraction("2.5", 2.5_f64)]
fn numbers_become_seconds(#[case] value: &str, #[case] expected: f64) {
    let loaded = settings(&source(value), &[]).expect("a number loads");
    assert_eq!(
        loaded.sse_keepalive_ping_interval_seconds,
        Some(PingSetting::Seconds(expected))
    );
}

#[rstest]
#[case::bad("bad", "bad")]
#[case::nan("nan", "nan")]
#[case::inf("inf", "inf")]
#[case::numeric_text("'1.5'", "1.5")]
fn strings_stay_text(#[case] value: &str, #[case] expected: &str) {
    let loaded = settings(&source(value), &[]).expect("a string loads");
    assert_eq!(
        loaded.sse_keepalive_ping_interval_seconds,
        Some(PingSetting::Text(expected.to_owned()))
    );
}

#[rstest]
#[case::boolean("true")]
#[case::list("[1, 2]")]
#[case::mapping("{seconds: 1}")]
fn values_outside_the_declared_type_name_the_key(#[case] value: &str) {
    match settings(&source(value), &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => assert_eq!(path, KEY),
        other => panic!("expected an invalid-scalar error, got {other:?}"),
    }
}

#[test]
fn an_environment_reference_is_resolved() {
    let loaded =
        settings(&source("os.environ/PING"), &[("PING", "2.5")]).expect("the reference resolves");
    assert_eq!(
        loaded.sse_keepalive_ping_interval_seconds,
        Some(PingSetting::Text("2.5".to_owned()))
    );
}

#[test]
fn a_missing_environment_reference_fails_the_load() {
    let error = settings(&source("os.environ/PING"), &[]).expect_err("the reference is missing");
    assert!(error.to_string().contains(KEY), "{error}");
}

#[test]
fn the_key_is_not_an_unsupported_key() {
    let loaded = settings(&source("2.5"), &[]).expect("the key is supported");
    assert_eq!(
        loaded.sse_keepalive_ping_interval_seconds,
        Some(PingSetting::Seconds(2.5_f64))
    );
}

#[rstest]
#[case::seconds("1", ConfigValue::Number(Number::from(1_u32)))]
#[case::disabled("0", ConfigValue::Number(Number::from(0_u32)))]
#[case::numeric_text("'1.5'", ConfigValue::Text("1.5".to_owned()))]
#[case::unset("null", ConfigValue::Null)]
fn deployment_intervals_stay_on_their_own_rows(#[case] value: &str, #[case] expected: ConfigValue) {
    let lookup = BTreeMap::new();
    let yaml = format!(
        "model_list:\n  - model_name: plain\n  - model_name: streaming\n    litellm_params:\n      keepalive_seconds: {value}\n"
    );
    let config = ConfigLoader { lookup }.load(&yaml).unwrap();
    assert_eq!(
        config
            .sections
            .assistant_keepalive
            .sse_keepalive_ping_interval_seconds,
        None
    );
    let Some(ConfigValue::List(rows)) = config.document.values.get("model_list") else {
        panic!("missing model list");
    };
    let [ConfigValue::Object(first), ConfigValue::Object(second)] = rows.as_slice() else {
        panic!("expected two deployments");
    };
    assert!(!first.contains_key("litellm_params"));
    let Some(ConfigValue::Object(params)) = second.get("litellm_params") else {
        panic!("missing deployment parameters");
    };
    assert_eq!(params.get("keepalive_seconds"), Some(&expected));
}

#[test]
fn deployment_intervals_resolve_references_in_model_list_order() {
    let yaml = "model_list:
  - model_name: plain
  - model_name: stream
    litellm_params: {keepalive_seconds: os.environ/PING}
  - model_name: stream
    litellm_params: {keepalive_seconds: 0}
  - model_name: other
    litellm_params: {keepalive_seconds: null}
litellm_settings:
  sse_keepalive_ping_interval_seconds: 7";
    let loaded = settings(yaml, &[("PING", "2.5")]).unwrap();
    assert_eq!(
        loaded.deployments,
        [
            None,
            Some(PingSetting::Text("2.5".to_owned())),
            Some(PingSetting::Seconds(0.0_f64)),
            None,
        ]
    );
    assert_eq!(
        loaded.sse_keepalive_ping_interval_seconds,
        Some(PingSetting::Seconds(7.0_f64))
    );
    assert!(matches!(
        settings(yaml, &[]),
        Err(ConfigError::MissingEnvironment { variable, path })
            if variable == "PING" && path == "model_list.1.litellm_params.keepalive_seconds"
    ));
}

#[test]
fn deployment_interval_does_not_claim_its_siblings() {
    let yaml = "model_list:\n  - model_name: one\n    litellm_params:\n      keepalive_seconds: 1\n      keepalive_second: 2\n";
    let error = settings(yaml, &[]).unwrap_err();
    assert!(
        matches!(error, ConfigError::Unsupported { paths } if paths == ["model_list.0.litellm_params.keepalive_second"])
    );
}

#[rstest]
#[case::boolean("true")]
#[case::mapping("{seconds: 1}")]
#[case::list("[1]")]
fn invalid_deployment_intervals_name_the_row(#[case] value: &str) {
    let yaml = format!(
        "model_list:\n  - model_name: one\n  - model_name: two\n    litellm_params:\n      keepalive_seconds: {value}\n"
    );
    let error = settings(&yaml, &[]).unwrap_err();
    assert!(
        matches!(error, ConfigError::InvalidScalar { path, .. } if path == "model_list.1.litellm_params.keepalive_seconds")
    );
}
