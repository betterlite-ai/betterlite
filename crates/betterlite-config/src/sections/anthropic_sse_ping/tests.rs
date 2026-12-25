#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::anthropic_sse_ping::Settings;
use crate::sections::assistant_keepalive::PingSetting;

const KEY: &str = "litellm_settings.anthropic_sse_ping_interval_seconds";

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .anthropic_sse_ping)
}

fn source(value: &str) -> String {
    format!("litellm_settings:\n  anthropic_sse_ping_interval_seconds: {value}")
}

#[rstest]
#[case::no_config("{}")]
#[case::no_key("litellm_settings: {}")]
#[case::null("litellm_settings:\n  anthropic_sse_ping_interval_seconds: null")]
#[case::empty("litellm_settings:\n  anthropic_sse_ping_interval_seconds:")]
fn absent_or_null_is_fifteen_seconds(#[case] config: &str) {
    let loaded = settings(config, &[]).expect("a config without the value loads");
    assert_eq!(loaded.interval, PingSetting::Seconds(15.0_f64));
}

#[rstest]
#[case::zero("0", 0.0_f64)]
#[case::negative("-1", -1.0_f64)]
#[case::integer("1", 1.0_f64)]
#[case::fraction("2.5", 2.5_f64)]
fn numbers_become_seconds(#[case] value: &str, #[case] expected: f64) {
    let loaded = settings(&source(value), &[]).expect("a number loads");
    assert_eq!(loaded.interval, PingSetting::Seconds(expected));
}

#[rstest]
#[case::word("abc", "abc")]
#[case::zero_text("'0'", "0")]
#[case::numeric_text("'1.5'", "1.5")]
#[case::nan("nan", "nan")]
fn strings_stay_as_written(#[case] value: &str, #[case] expected: &str) {
    let loaded = settings(&source(value), &[]).expect("a string loads");
    assert_eq!(loaded.interval, PingSetting::Text(expected.to_owned()));
}

#[rstest]
#[case::boolean("true")]
#[case::list("[1, 2]")]
#[case::mapping("{seconds: 1}")]
fn other_types_name_the_key(#[case] value: &str) {
    match settings(&source(value), &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => assert_eq!(path, KEY),
        other => panic!("expected an invalid-scalar error, got {other:?}"),
    }
}

#[test]
fn the_keepalive_key_is_left_alone() {
    let config = "litellm_settings:\n  sse_keepalive_ping_interval_seconds: 3";
    let loaded = settings(config, &[]).expect("the other ping key loads");
    assert_eq!(loaded.interval, PingSetting::Seconds(15.0_f64));
}

#[test]
fn the_key_is_supported() {
    let loaded = settings(&source("1"), &[]).expect("the key is not an unsupported key");
    assert_eq!(loaded.interval, PingSetting::Seconds(1.0_f64));
}

// every anthropic_sse_ping seed loads through the gateway's loader to one of the three shapes it seeds
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/anthropic-sse-ping-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let loaded = settings(&source, &[]).expect("every corpus seed loads");
    let seeded = [
        PingSetting::Seconds(1.0_f64),
        PingSetting::Text("abc".to_owned()),
        PingSetting::Seconds(15.0_f64),
    ];
    assert!(seeded.contains(&loaded.interval), "{loaded:?}");
}

#[test]
fn an_environment_reference_is_resolved() {
    let loaded =
        settings(&source("os.environ/PING"), &[("PING", "2.5")]).expect("the reference resolves");
    assert_eq!(loaded.interval, PingSetting::Text("2.5".to_owned()));
}

// docs/deviations/B7980.yaml: LiteLLM stores None here and starts with the pings off
#[test]
fn a_missing_environment_reference_fails_the_load() {
    match settings(&source("os.environ/PING"), &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "PING");
            assert_eq!(path, KEY);
        }
        other => panic!("expected a missing-environment error, got {other:?}"),
    }
}
