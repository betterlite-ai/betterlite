#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::cooldown_state::CooldownStateSettings;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<CooldownStateSettings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| *config.sections.cooldown_state)
}

fn loaded(source: &str, environment: &[(&str, &str)]) -> CooldownStateSettings {
    load(source, environment).unwrap()
}

#[test]
fn an_empty_config_takes_the_litellm_defaults() {
    let settings = loaded("{}", &[]);
    assert!(!settings.enable_health_check_routing);
    assert_eq!(settings.staleness_threshold.to_bits(), 600.0_f64.to_bits());
    assert!(!settings.ignore_transient_errors);
    assert_eq!(settings.read_interval_seconds.to_bits(), 1.0_f64.to_bits());
}

#[rstest]
#[case::enable_health_check_routing(
    "general_settings: {enable_health_check_routing: true}",
    &[],
    CooldownStateSettings {
        enable_health_check_routing: true,
        staleness_threshold: 600.0,
        ignore_transient_errors: false,
        read_interval_seconds: 1.0,
        read_batch_capacity: 1000,
    }
)]
#[case::health_check_staleness_threshold(
    "general_settings: {health_check_staleness_threshold: 90}",
    &[],
    CooldownStateSettings {
        enable_health_check_routing: false,
        staleness_threshold: 90.0,
        ignore_transient_errors: false,
        read_interval_seconds: 1.0,
        read_batch_capacity: 1000,
    }
)]
#[case::a_fractional_threshold(
    "general_settings: {health_check_staleness_threshold: 2.5}",
    &[],
    CooldownStateSettings {
        enable_health_check_routing: false,
        staleness_threshold: 2.5,
        ignore_transient_errors: false,
        read_interval_seconds: 1.0,
        read_batch_capacity: 1000,
    }
)]
#[case::a_threshold_from_the_environment(
    "general_settings: {health_check_staleness_threshold: os.environ/STALENESS_SECONDS}",
    &[("STALENESS_SECONDS", "45")],
    CooldownStateSettings {
        enable_health_check_routing: false,
        staleness_threshold: 45.0,
        ignore_transient_errors: false,
        read_interval_seconds: 1.0,
        read_batch_capacity: 1000,
    }
)]
#[case::health_check_ignore_transient_errors(
    "general_settings: {health_check_ignore_transient_errors: true}",
    &[],
    CooldownStateSettings {
        enable_health_check_routing: false,
        staleness_threshold: 600.0,
        ignore_transient_errors: true,
        read_interval_seconds: 1.0,
        read_batch_capacity: 1000,
    }
)]
fn each_key_alone_is_read(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: CooldownStateSettings,
) {
    assert_eq!(loaded(source, environment), expected);
}

#[rstest]
#[case::enable_health_check_routing("general_settings: {enable_health_check_routing: null}")]
#[case::health_check_staleness_threshold(
    "general_settings: {health_check_staleness_threshold: null}"
)]
#[case::health_check_ignore_transient_errors(
    "general_settings: {health_check_ignore_transient_errors: null}"
)]
fn an_explicit_null_takes_the_default(#[case] source: &str) {
    assert_eq!(loaded(source, &[]), CooldownStateSettings::default());
}

#[rstest]
#[case::unset("{}", &[], 600.0_f64)]
#[case::reads_the_environment("{}", &[("DEFAULT_HEALTH_CHECK_INTERVAL", "42")], 84.0_f64)]
#[case::empty_is_unset("{}", &[("DEFAULT_HEALTH_CHECK_INTERVAL", "")], 600.0_f64)]
#[case::blank_is_unset("{}", &[("DEFAULT_HEALTH_CHECK_INTERVAL", "  ")], 600.0_f64)]
#[case::a_configured_threshold_wins(
    "general_settings: {health_check_staleness_threshold: 5}",
    &[("DEFAULT_HEALTH_CHECK_INTERVAL", "10")],
    5.0_f64
)]
fn the_staleness_threshold_defaults_to_twice_the_health_check_interval(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: f64,
) {
    assert_eq!(
        loaded(source, environment).staleness_threshold.to_bits(),
        expected.to_bits()
    );
}

#[rstest]
#[case::not_a_number("{}", "abc")]
// LiteLLM parses the variable at import, so a configured threshold does not spare a malformed value
#[case::a_configured_threshold_does_not_spare_it(
    "general_settings: {health_check_staleness_threshold: 5}",
    "abc"
)]
fn a_malformed_default_health_check_interval_names_the_variable(
    #[case] source: &str,
    #[case] value: &str,
) {
    let error = load(source, &[("DEFAULT_HEALTH_CHECK_INTERVAL", value)]).unwrap_err();
    assert_eq!(error.category(), "environment");
    assert!(error.to_string().contains("DEFAULT_HEALTH_CHECK_INTERVAL"));
}

#[rstest]
#[case::unset("{}", &[], 1.0_f64)]
#[case::reads_the_environment("{}", &[("DEFAULT_COOLDOWN_REDIS_READ_INTERVAL_SECONDS", "0.25")], 0.25_f64)]
#[case::empty_is_unset("{}", &[("DEFAULT_COOLDOWN_REDIS_READ_INTERVAL_SECONDS", "")], 1.0_f64)]
#[case::blank_is_unset("{}", &[("DEFAULT_COOLDOWN_REDIS_READ_INTERVAL_SECONDS", "  ")], 1.0_f64)]
fn the_redis_read_interval_defaults_to_one_second(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: f64,
) {
    let settings = loaded(source, environment);
    assert_eq!(settings.read_interval_seconds.to_bits(), expected.to_bits());
    // the interval variable leaves the other settings at their own defaults
    assert_eq!(settings.staleness_threshold.to_bits(), 600.0_f64.to_bits());
    assert!(!settings.enable_health_check_routing);
}

#[test]
fn a_batch_cache_size_of_two_is_read() {
    let settings = loaded("{}", &[("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", "2")]);
    assert_eq!(settings.read_batch_capacity, 2);
}

#[rstest]
#[case::unset(&[], 1000)]
#[case::zero_keeps_no_reservations(&[("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", "0")], 0)]
#[case::empty_is_unset(&[("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", "")], 1000)]
#[case::blank_is_unset(&[("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", "  ")], 1000)]
fn the_read_batch_capacity_defaults_to_a_thousand(
    #[case] environment: &[(&str, &str)],
    #[case] expected: usize,
) {
    assert_eq!(loaded("{}", environment).read_batch_capacity, expected);
}

#[rstest]
#[case::not_a_number("abc")]
#[case::negative("-1")]
#[case::fractional("2.5")]
fn a_malformed_batch_cache_size_names_the_variable(#[case] value: &str) {
    let error = load("{}", &[("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE", value)]).unwrap_err();
    assert_eq!(error.category(), "environment");
    assert!(
        error
            .to_string()
            .contains("DEFAULT_MAX_REDIS_BATCH_CACHE_SIZE")
    );
}

#[rstest]
#[case::not_a_number("abc")]
#[case::a_colon("12:30")]
fn a_malformed_redis_read_interval_names_the_variable(#[case] value: &str) {
    let error = load(
        "{}",
        &[("DEFAULT_COOLDOWN_REDIS_READ_INTERVAL_SECONDS", value)],
    )
    .unwrap_err();
    assert_eq!(error.category(), "environment");
    assert!(
        error
            .to_string()
            .contains("DEFAULT_COOLDOWN_REDIS_READ_INTERVAL_SECONDS")
    );
}

#[rstest]
#[case::enable_health_check_routing("general_settings: {enable_health_check_routing: \"true\"}")]
#[case::health_check_staleness_threshold(
    "general_settings: {health_check_staleness_threshold: true}"
)]
#[case::health_check_ignore_transient_errors(
    "general_settings: {health_check_ignore_transient_errors: []}"
)]
fn a_wrong_typed_key_names_its_path(#[case] source: &str) {
    let error = load(source, &[]).unwrap_err();
    assert_eq!(error.category(), "invalid_scalar");
    assert!(error.to_string().contains("general_settings."));
}
