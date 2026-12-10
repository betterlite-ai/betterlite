#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::deployment::Deployment;
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::health_probe_policy::Settings;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.health_probe_policy)
}

fn loaded(source: &str, environment: &[(&str, &str)]) -> Settings {
    load(source, environment).unwrap()
}

#[test]
fn an_empty_config_takes_the_litellm_defaults() {
    let settings = loaded("{}", &[]);
    assert!(!settings.skip_disabled_models);
    assert!(settings.model_groups.is_none());
    assert!(settings.max_tokens.is_none());
    assert!(settings.max_tokens_reasoning.is_none());
    assert_eq!(settings.timeout, Duration::from_secs(60));
    assert_eq!(settings.prompt, "test from litellm");
    assert!(settings.deployments.is_empty());
}

#[rstest]
#[case::absent("{}")]
#[case::explicit_false("general_settings: {health_check_skip_disabled_background_models: false}")]
fn the_skip_disabled_flag_defaults_to_false(#[case] source: &str) {
    assert!(!loaded(source, &[]).skip_disabled_models);
}

#[test]
fn the_skip_disabled_flag_reads_the_general_setting() {
    let settings = loaded(
        "general_settings: {health_check_skip_disabled_background_models: true}",
        &[],
    );
    assert!(settings.skip_disabled_models);
}

#[test]
fn a_malformed_skip_disabled_flag_fails_at_startup() {
    let error = load(
        "general_settings: {health_check_skip_disabled_background_models: sometimes}",
        &[],
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { path, .. }
            if path == "general_settings.health_check_skip_disabled_background_models"
    ));
}

#[rstest]
#[case::absent("{}")]
#[case::explicit_null("general_settings: {background_health_check_model_groups: null}")]
fn unset_model_groups_cover_every_deployment(#[case] source: &str) {
    assert!(loaded(source, &[]).model_groups.is_none());
}

#[test]
fn an_empty_model_group_list_covers_no_deployment() {
    let settings = loaded(
        "general_settings: {background_health_check_model_groups: []}",
        &[],
    );
    assert_eq!(settings.model_groups, Some(BTreeSet::new()));
}

#[test]
fn model_groups_parse_into_a_set_with_duplicates_removed() {
    let settings = loaded(
        "general_settings:\n  background_health_check_model_groups: [gpt-4o, claude, gpt-4o]\n",
        &[],
    );
    let expected: BTreeSet<String> = ["gpt-4o", "claude"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    assert_eq!(settings.model_groups, Some(expected));
}

#[rstest]
#[case::a_string("general_settings: {background_health_check_model_groups: gpt-4o}")]
#[case::a_number("general_settings: {background_health_check_model_groups: 4}")]
#[case::a_list_with_a_number(
    "general_settings: {background_health_check_model_groups: [gpt-4o, 4]}"
)]
fn malformed_model_groups_fail_at_startup(#[case] source: &str) {
    let error = load(source, &[]).unwrap_err();
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { path, .. }
            if path == "general_settings.background_health_check_model_groups"
    ));
}

#[rstest]
#[case::unset(&[])]
#[case::blank(&[("BACKGROUND_HEALTH_CHECK_MAX_TOKENS", "")])]
#[case::not_a_number(&[("BACKGROUND_HEALTH_CHECK_MAX_TOKENS", "many")])]
fn an_unreadable_token_limit_counts_as_unset(#[case] environment: &[(&str, &str)]) {
    assert!(loaded("{}", environment).max_tokens.is_none());
}

#[test]
fn the_token_limit_reads_the_environment() {
    let settings = loaded("{}", &[("BACKGROUND_HEALTH_CHECK_MAX_TOKENS", "32")]);
    assert_eq!(settings.max_tokens, Some(32));
}

#[test]
fn the_reasoning_token_limit_reads_its_own_environment() {
    let settings = loaded(
        "{}",
        &[
            ("BACKGROUND_HEALTH_CHECK_MAX_TOKENS", "32"),
            ("BACKGROUND_HEALTH_CHECK_MAX_TOKENS_REASONING", "64"),
        ],
    );
    assert_eq!(settings.max_tokens, Some(32));
    assert_eq!(settings.max_tokens_reasoning, Some(64));
}

#[test]
fn a_malformed_reasoning_token_limit_counts_as_unset() {
    let settings = loaded(
        "{}",
        &[("BACKGROUND_HEALTH_CHECK_MAX_TOKENS_REASONING", "lots")],
    );
    assert!(settings.max_tokens_reasoning.is_none());
}

#[rstest]
#[case::unset(&[], 60)]
#[case::blank(&[("HEALTH_CHECK_TIMEOUT_SECONDS", "")], 60)]
#[case::set(&[("HEALTH_CHECK_TIMEOUT_SECONDS", "5")], 5)]
#[case::zero(&[("HEALTH_CHECK_TIMEOUT_SECONDS", "0")], 0)]
fn the_timeout_reads_the_environment(#[case] environment: &[(&str, &str)], #[case] expected: u64) {
    assert_eq!(
        loaded("{}", environment).timeout,
        Duration::from_secs(expected)
    );
}

#[test]
fn a_malformed_timeout_fails_at_startup() {
    let error = load("{}", &[("HEALTH_CHECK_TIMEOUT_SECONDS", "soon")]).unwrap_err();
    assert!(matches!(error, ConfigError::Environment { .. }));
}

#[test]
fn a_negative_timeout_counts_as_zero() {
    let settings = loaded("{}", &[("HEALTH_CHECK_TIMEOUT_SECONDS", "-5")]);
    assert_eq!(settings.timeout, Duration::ZERO);
}

#[rstest]
#[case::unset(&[], "test from litellm")]
#[case::blank(&[("DEFAULT_HEALTH_CHECK_PROMPT", "")], "")]
#[case::set(&[("DEFAULT_HEALTH_CHECK_PROMPT", "ping")], "ping")]
fn the_prompt_reads_the_environment(#[case] environment: &[(&str, &str)], #[case] expected: &str) {
    assert_eq!(loaded("{}", environment).prompt, expected);
}

#[test]
fn every_model_info_key_reads_from_its_deployment_in_file_order() {
    let source = "
model_list:
  - model_name: first
    model_info:
      mode: embedding
      health_check_timeout: 2.5
      disable_background_health_check: true
      health_check_params: {mediaSource: S3}
      health_check_model: gpt-4o-mini
      health_check_max_tokens: 16
      health_check_max_tokens_reasoning: 32
      health_check_max_tokens_non_reasoning: 8
      health_check_supports_max_tokens: false
      health_check_reasoning_effort: none
      health_check_voice: alloy
  - model_name: second
    model_info: {mode: chat, health_check_timeout: 7}
";
    let settings = loaded(source, &[]);
    let first = &settings.deployments[0];
    assert_eq!(first.mode.as_deref(), Some("embedding"));
    assert_eq!(first.timeout, Some(2.5_f64));
    assert_eq!(first.background_disabled, Some(true));
    let params = JsonObject::from([("mediaSource".to_owned(), Json::Text("S3".to_owned()))]);
    assert_eq!(first.params.as_ref(), Some(&params));
    assert_eq!(first.model.as_deref(), Some("gpt-4o-mini"));
    assert_eq!(first.max_tokens, Some(16));
    assert_eq!(first.max_tokens_reasoning, Some(32));
    assert_eq!(first.max_tokens_non_reasoning, Some(8));
    assert_eq!(first.supports_max_tokens, Some(false));
    assert_eq!(first.reasoning_effort.as_deref(), Some("none"));
    assert_eq!(first.voice.as_deref(), Some("alloy"));
    let second = &settings.deployments[1];
    assert_eq!(second.mode.as_deref(), Some("chat"));
    assert_eq!(second.timeout, Some(7.0_f64));
}

#[test]
fn model_info_nulls_and_absences_leave_every_key_unset() {
    let source = "
model_list:
  - model_name: first
    model_info:
      mode: null
      health_check_timeout: null
      disable_background_health_check: null
      health_check_params: null
      health_check_model: null
      health_check_max_tokens: null
      health_check_max_tokens_reasoning: null
      health_check_max_tokens_non_reasoning: null
      health_check_supports_max_tokens: null
      health_check_reasoning_effort: null
      health_check_voice: null
  - model_name: second
    model_info: null
";
    assert_eq!(
        loaded(source, &[]).deployments,
        vec![Deployment::default(), Deployment::default()]
    );
}

#[test]
fn a_deployment_without_model_info_has_no_probe_overrides() {
    let source = "
model_list:
  - model_name: first
  - model_name: second
    model_info: {}
";
    assert_eq!(
        loaded(source, &[]).deployments,
        vec![Deployment::default(), Deployment::default()]
    );
}

#[rstest]
#[case::timeout_as_text("health_check_timeout", "soon")]
#[case::mode_as_number("mode", "4")]
#[case::max_tokens_as_float("health_check_max_tokens", "1.5")]
#[case::params_as_list("health_check_params", "[a]")]
#[case::disable_background_as_number("disable_background_health_check", "1")]
#[case::reasoning_effort_as_bool("health_check_reasoning_effort", "true")]
#[case::voice_as_list("health_check_voice", "[alloy]")]
fn probe_values_outside_the_declared_type_name_their_path(#[case] key: &str, #[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: first\n    model_info: {{mode: chat}}\n  - model_name: second\n    model_info: {{{key}: {value}}}\n"
    );
    let error = load(&source, &[]).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::InvalidScalar { path, .. } if path == &format!("model_list.1.model_info.{key}")
    ));
}

#[test]
fn an_unread_model_info_key_stays_unsupported() {
    let source = "
model_list:
  - model_name: first
    model_info:
      adaptive_router_preferences:
        quality_tier: 2
        confidence: 0.9
";
    let error = load(source, &[]).unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected unsupported keys, got {error:?}");
    };
    assert!(
        paths
            .iter()
            .any(|path| path.ends_with("adaptive_router_preferences.?.confidence")),
        "{paths:?}"
    );
}

#[test]
fn the_shipped_probe_keys_load_without_an_unsupported_error() {
    let source = "
model_list:
  - model_name: embedder
    model_info: {mode: embedding}
  - model_name: chatter
    model_info: {health_check_timeout: 1}
";
    let settings = loaded(source, &[]);
    assert_eq!(settings.deployments[0].mode.as_deref(), Some("embedding"));
    assert_eq!(settings.deployments[1].timeout, Some(1.0_f64));
}

#[rstest]
#[case::zero("0", 0.0_f64)]
#[case::negative("-3.5", -3.5_f64)]
fn health_check_timeouts_keep_the_configured_value(#[case] declared: &str, #[case] expected: f64) {
    let source = format!(
        "model_list:\n  - model_name: first\n    model_info: {{health_check_timeout: {declared}}}\n"
    );
    let settings = loaded(&source, &[]);
    assert_eq!(settings.deployments[0].timeout, Some(expected));
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/health-probe-model-info-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let settings = loaded(&source, &[]);
    assert!(!settings.deployments.is_empty());
    let all_keys = path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.contains("all-keys"));
    let first = &settings.deployments[0];
    if all_keys {
        assert_eq!(first.mode.as_deref(), Some("chat"));
        assert_eq!(first.timeout, Some(2.5_f64));
        assert_eq!(first.max_tokens_non_reasoning, Some(8));
    } else {
        assert_eq!(first.mode.as_deref(), Some("embedding"));
        assert_eq!(first.timeout, Some(1.0_f64));
    }
}
