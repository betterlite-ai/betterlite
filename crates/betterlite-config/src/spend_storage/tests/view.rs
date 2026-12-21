use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use betterlite_db::spend_retention::batches::settings::SettingValue;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{environment, load};
use crate::sections::Section;
use crate::sections::settings::JsonValue;
use crate::spend_storage::{
    Raw, Settings, decode_spend_storage_policy, load_spend_storage_policy, runtime_store_prompts,
};

#[test]
fn defaults_match_an_empty_document() {
    let loaded = load_spend_storage_policy("", &environment(&[])).unwrap();
    assert_eq!(loaded, Settings::default());
}

#[test]
fn view_reports_an_unknown_general_settings_key() {
    let source = "general_settings:
  vendor_flag: 1
  maximum_spend_logs_retention_period: 30d
  disable_spend_logs: true
  maximum_spend_logs_cleanup_cron: \"0 3 * * *\"
";
    let (raw, ignored) = <Raw as Section>::parse(source).unwrap();
    assert_eq!(
        ignored,
        BTreeSet::from(["general_settings.vendor_flag".to_owned()])
    );
    assert_eq!(
        raw.retention.spend_logs_retention,
        Some(SettingValue::Text("30d".to_owned()))
    );
}

#[test]
fn view_reports_an_unknown_litellm_settings_key() {
    let source = "litellm_settings:
  vendor_flag: 1
  cold_storage_custom_logger: s3_v2
";
    let (_, ignored) = <Raw as Section>::parse(source).unwrap();
    assert_eq!(
        ignored,
        BTreeSet::from(["litellm_settings.vendor_flag".to_owned()])
    );
}

#[test]
fn view_reports_an_unknown_top_level_key() {
    let (_, ignored) = <Raw as Section>::parse("vendor_top: true\n").unwrap();
    assert_eq!(ignored, BTreeSet::from(["vendor_top".to_owned()]));
}

#[test]
fn reads_every_retention_and_cleanup_schedule_key() {
    let source = "general_settings:
  maximum_spend_logs_cleanup_batch_size: 250
  maximum_spend_logs_cleanup_max_batches: 40
  maximum_spend_logs_cleanup_run_budget: 10m
  maximum_spend_logs_cleanup_batch_timeout: 90s
  maximum_spend_logs_retention_period: 30d
  maximum_autorouter_session_retention_period: 12h
  maximum_health_check_retention_period: 7
  maximum_daily_tag_spend_retention_period: 90d
  use_spend_logs_partitioning: true
  maximum_spend_logs_cleanup_cron: \"0 3 * * *\"
  maximum_spend_logs_retention_interval: 1h
";
    let (raw, ignored) = <Raw as Section>::parse(source).unwrap();
    assert!(ignored.is_empty());
    assert_eq!(
        raw.general_settings._cleanup_cron,
        JsonValue::String("0 3 * * *".to_owned())
    );
    assert_eq!(
        raw.general_settings._retention_interval,
        JsonValue::String("1h".to_owned())
    );
    let general = &raw.retention;
    assert!(general.batch_size.is_some());
    assert!(general.max_batches.is_some());
    assert!(general.run_budget.is_some());
    assert!(general.batch_timeout.is_some());
    assert!(general.spend_logs_retention.is_some());
    assert!(general.session_retention.is_some());
    assert!(general.health_check_retention.is_some());
    assert!(general.tag_spend_retention.is_some());
    assert!(general.use_spend_logs_partitioning.is_some());
}

#[test]
fn cleanup_schedule_values_load_unchanged() {
    let source = "general_settings:
  maximum_spend_logs_cleanup_cron: \"not a cron\"
  maximum_spend_logs_retention_interval: soon
";
    let (raw, ignored) = <Raw as Section>::parse(source).unwrap();
    assert!(ignored.is_empty());
    assert_eq!(
        raw.general_settings._cleanup_cron,
        JsonValue::String("not a cron".to_owned())
    );
    assert_eq!(
        raw.general_settings._retention_interval,
        JsonValue::String("soon".to_owned())
    );
}

#[test]
fn retention_keys_reach_the_loaded_policy() {
    let loaded = load(
        "general_settings:\n  maximum_spend_logs_retention_period: 30d\n",
        &[],
    );
    assert_eq!(
        loaded.retention.general.spend_logs_retention,
        Some(SettingValue::Text("30d".to_owned()))
    );
}

#[rstest]
#[case::general_settings("general_settings: null")]
#[case::litellm_settings("litellm_settings: null")]
fn null_settings_blocks_keep_the_defaults(#[case] source: &str) {
    assert_eq!(load(source, &[]), Settings::default());
}

#[rstest]
#[case::env_true(false, Some("true"), true)]
#[case::env_upper(false, Some("TRUE"), true)]
#[case::env_padded(false, Some(" true "), true)]
#[case::env_yes(false, Some("yes"), false)]
#[case::env_false(false, Some("false"), false)]
#[case::env_unset(false, None, false)]
#[case::flag_true(true, None, true)]
#[case::flag_true_env_false(true, Some("false"), true)]
fn runtime_store_prompts_reads_the_live_value(
    #[case] configured: bool,
    #[case] environment: Option<&str>,
    #[case] expected: bool,
) {
    assert_eq!(runtime_store_prompts(configured, environment), expected);
}

#[test]
fn loaded_store_prompts_flag_ignores_the_environment() {
    let source = "general_settings:\n  store_prompts_in_spend_logs: false\n";
    let loaded = load(source, &[("STORE_PROMPTS_IN_SPEND_LOGS", "true")]);
    assert!(!loaded.store_prompts_in_spend_logs);
}

#[test]
fn runtime_store_prompts_combines_flag_and_environment() {
    assert!(runtime_store_prompts(false, Some("true")));
    assert!(runtime_store_prompts(false, Some("TRUE")));
    assert!(runtime_store_prompts(true, None));
    assert!(runtime_store_prompts(true, Some("false")));
    assert!(!runtime_store_prompts(false, Some("yes")));
    assert!(!runtime_store_prompts(false, None));
}

#[rstest]
#[case::ignore("ignore")]
#[case::wrong_case("Omit")]
#[case::empty_text("\"\"")]
fn unknown_missing_session_text_loads_as_none(#[case] value: &str) {
    let source = format!("general_settings:\n  missing_session_id: {value}\n");
    assert_eq!(load(&source, &[]).missing_session_id, None);
}

#[rstest]
#[case::inf("inf", Decimal::MAX)]
#[case::nan("NaN", Decimal::ZERO)]
#[case::neg_inf("-inf", Decimal::ZERO)]
fn non_finite_budget_text_loads(#[case] text: &str, #[case] expected: Decimal) {
    let source = format!("litellm_settings:\n  max_budget: \"{text}\"\n");
    let loaded = load_spend_storage_policy(&source, &environment(&[])).unwrap();
    assert_eq!(loaded.max_budget, expected);
    let row =
        format!("{{\"litellm_settings\":{{\"max_budget\":\"{text}\"}},\"environment\":{{}}}}");
    let decoded = decode_spend_storage_policy(row.as_bytes()).unwrap();
    assert_eq!(decoded.max_budget, expected);
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/spend-storage-view-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    drop(load_spend_storage_policy(&source, &environment(&[])));
}
