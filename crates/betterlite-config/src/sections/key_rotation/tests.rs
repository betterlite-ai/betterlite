#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::key_rotation::{
    CHECK_INTERVAL_VARIABLE, DEFAULT_CHECK_INTERVAL_SECONDS, DEFAULT_LOCK_TTL_SECONDS,
    ENABLED_VARIABLE, GRACE_PERIOD_VARIABLE, LOCK_TTL_VARIABLE, MINIMUM_LOCK_TTL_SECONDS, Settings,
};

fn load(environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load("")
        .map(|config| config.sections.key_rotation)
}

#[rstest]
#[case::defaults(
    &[],
    Settings {
        enabled: false,
        check_interval_seconds: DEFAULT_CHECK_INTERVAL_SECONDS,
        lock_ttl_seconds: DEFAULT_LOCK_TTL_SECONDS,
        grace_period: None,
    }
)]
#[case::every_binding_set(
    &[
        (ENABLED_VARIABLE, "true"),
        (CHECK_INTERVAL_VARIABLE, "3600"),
        (LOCK_TTL_VARIABLE, "900"),
        (GRACE_PERIOD_VARIABLE, "1h"),
    ],
    Settings {
        enabled: true,
        check_interval_seconds: 3600,
        lock_ttl_seconds: 900,
        grace_period: Some(String::from("1h")),
    }
)]
fn rotation_env_defaults(#[case] environment: &[(&str, &str)], #[case] expected: Settings) {
    let settings = load(environment).expect("the rotation settings load");
    assert_eq!(settings, expected);
}

#[rstest]
#[case::plain("true", true)]
#[case::upper_case("TRUE", true)]
#[case::mixed_case("True", true)]
#[case::padded(" true ", true)]
#[case::false_text("false", false)]
#[case::one("1", true)]
#[case::zero("0", false)]
#[case::yes("yes", true)]
#[case::no("no", false)]
#[case::on("on", true)]
#[case::off("off", false)]
#[case::empty("", false)]
fn rotation_true_only(#[case] value: &'static str, #[case] expected: bool) {
    let settings = load(&[(ENABLED_VARIABLE, value)]).expect("the flag loads");
    assert_eq!(settings.enabled, expected);
}

#[rstest]
#[case::unknown_word("enabled")]
#[case::truthy_word("yes please")]
fn unrecognized_enabled_stops_startup(#[case] value: &'static str) {
    let error = load(&[(ENABLED_VARIABLE, value)]).expect_err("unknown bool text stops startup");
    let ConfigError::Environment {
        source: EnvError::Bool { name },
    } = error
    else {
        panic!("unknown bool text must be an environment bool error");
    };
    assert_eq!(name.as_str(), ENABLED_VARIABLE);
}

#[rstest]
#[case::text("abc")]
#[case::empty("")]
#[case::spaces("  ")]
#[case::float("1.5")]
#[case::suffixed("86400s")]
fn invalid_interval_stops_startup(#[case] value: &'static str) {
    let error = load(&[(CHECK_INTERVAL_VARIABLE, value)]).expect_err("invalid text stops startup");
    assert_eq!(
        error.to_string(),
        format!("environment variable {CHECK_INTERVAL_VARIABLE} must be a number")
    );
    let ConfigError::Environment { source } = error else {
        panic!("an invalid interval is an environment error, got a different category");
    };
    assert_eq!(
        source,
        EnvError::Number {
            name: CHECK_INTERVAL_VARIABLE.to_owned()
        }
    );
}

#[rstest]
#[case::text("abc")]
#[case::empty("")]
#[case::spaces("  ")]
#[case::float("600.0")]
#[case::suffixed("600s")]
fn invalid_lock_ttl_stops_startup(#[case] value: &'static str) {
    let error = load(&[(LOCK_TTL_VARIABLE, value)]).expect_err("invalid text stops startup");
    assert_eq!(
        error.to_string(),
        format!("environment variable {LOCK_TTL_VARIABLE} must be a number")
    );
}

#[rstest]
#[case::default("", 600)]
#[case::below_floor("100", 300)]
#[case::zero("0", 300)]
#[case::negative("-5", 300)]
#[case::just_below("299", 300)]
#[case::at_floor("300", 300)]
#[case::just_above("301", 301)]
#[case::above_floor("900", 900)]
fn lock_ttl_floor(#[case] value: &str, #[case] expected: i64) {
    let environment: Vec<(&str, &str)> = if value.is_empty() {
        Vec::new()
    } else {
        vec![(LOCK_TTL_VARIABLE, value)]
    };
    let settings = load(&environment).expect("the lock TTL loads");
    assert_eq!(settings.lock_ttl_seconds, expected);
    assert!(settings.lock_ttl_seconds >= MINIMUM_LOCK_TTL_SECONDS);
}

#[rstest]
#[case::unset(None, None)]
#[case::empty(Some(""), None)]
#[case::text(Some("2d"), Some("2d"))]
#[case::spaces_are_a_value(Some(" "), Some(" "))]
fn grace_empty_to_none(
    #[case] value: Option<&'static str>,
    #[case] expected: Option<&'static str>,
) {
    let environment: Vec<(&str, &str)> = value
        .map(|text| vec![(GRACE_PERIOD_VARIABLE, text)])
        .unwrap_or_default();
    let settings = load(&environment).expect("the grace period loads");
    assert_eq!(settings.grace_period.as_deref(), expected);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/key-rotation-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([(LOCK_TTL_VARIABLE.to_owned(), "450".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    let settings = config.sections.key_rotation;
    assert_eq!(settings.lock_ttl_seconds, 450);
    assert_eq!(
        settings.check_interval_seconds,
        DEFAULT_CHECK_INTERVAL_SECONDS
    );
    assert!(!settings.enabled);
}
