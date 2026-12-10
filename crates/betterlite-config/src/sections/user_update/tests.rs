#![cfg(test)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, SecondsFormat, Utc};
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use serde_json::Number;

use crate::loader::ConfigLoader;
use crate::sections::budget_reset::BudgetResetSettings;
use crate::sections::user_update::Settings;

const NOW: &str = "2026-03-01T12:00:00Z";

fn settings(source: &str) -> Settings {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the settings load")
    .sections
    .user_update
}

fn now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(NOW)
        .expect("a timestamp")
        .with_timezone(&Utc)
}

fn reset_text(duration: &str) -> String {
    let database = TimeZoneDatabase::from_env();
    let reset =
        compute_budget_reset_at(duration, &BudgetResetSettings::default(), now(), &database)
            .expect("the configured duration is valid");
    reset.instant.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn defaults(source: &str, values: &mut BTreeMap<String, JsonData>) -> bool {
    let settings = settings(source);
    let called = Cell::new(false);
    settings
        .apply_update_defaults(values, Some("internal_user"), |_duration| {
            called.set(true);
            Ok::<JsonData, ()>(JsonData::String(reset_text("1d")))
        })
        .expect("the defaults apply");
    called.get()
}

const CONFIGURED: &str = "\
litellm_settings:
  max_internal_user_budget: 20.0
  internal_user_budget_duration: 1d
";

#[test]
fn settings_default_to_none() {
    assert_eq!(settings("litellm_settings: {}\n"), Settings::default());
}

#[test]
fn internal_role_defaults() {
    let mut values = BTreeMap::new();
    assert!(defaults(CONFIGURED, &mut values));
    assert_eq!(
        values.get("max_budget"),
        Some(&JsonData::Number(Number::from_f64(20.0).expect("a number")))
    );
    assert_eq!(
        values.get("budget_duration"),
        Some(&JsonData::String("1d".to_owned()))
    );
    assert_eq!(
        values.get("budget_reset_at"),
        Some(&JsonData::String(reset_text("1d")))
    );
    // A role other than internal_user takes no budget defaults.
    let mut viewer = BTreeMap::new();
    let settings = settings(CONFIGURED);
    settings
        .apply_update_defaults(&mut viewer, Some("internal_user_viewer"), |_duration| {
            Ok::<JsonData, ()>(JsonData::Null)
        })
        .expect("no default applies");
    assert!(viewer.is_empty());
}

#[test]
fn explicit_null_suppresses_defaults() {
    let mut values = BTreeMap::from([
        ("max_budget".to_owned(), JsonData::Null),
        ("budget_duration".to_owned(), JsonData::Null),
    ]);
    assert!(!defaults(CONFIGURED, &mut values));
    assert_eq!(values.get("max_budget"), Some(&JsonData::Null));
    assert_eq!(values.get("budget_duration"), Some(&JsonData::Null));
    assert_eq!(values.get("budget_reset_at"), None);
}

#[test]
fn default_duration_errors() {
    let mut values = BTreeMap::new();
    let settings = settings(
        "litellm_settings:\n  max_internal_user_budget: 20.0\n  internal_user_budget_duration: not-a-duration\n",
    );
    let database = TimeZoneDatabase::from_env();
    settings
        .apply_update_defaults(&mut values, Some("internal_user"), |duration| {
            compute_budget_reset_at(duration, &BudgetResetSettings::default(), now(), &database)
                .map(|reset| JsonData::String(reset.instant.to_rfc3339()))
        })
        .expect_err("the invalid configured duration is not replaced");
    assert_eq!(
        values.get("budget_duration"),
        Some(&JsonData::String("not-a-duration".to_owned()))
    );
    assert_eq!(values.get("budget_reset_at"), None);
}

// this corpus replay runs under the gate's replay filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/user-update-*")] path: PathBuf) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let settings = settings(&source);
    assert!(settings.max_internal_user_budget.is_some());
    let mut values = BTreeMap::new();
    let database = TimeZoneDatabase::from_env();
    settings
        .apply_update_defaults(&mut values, Some("internal_user"), |duration| {
            compute_budget_reset_at(duration, &BudgetResetSettings::default(), now(), &database)
                .map(|reset| JsonData::String(reset.instant.to_rfc3339()))
        })
        .expect("the corpus duration is valid");
    assert!(values.contains_key("max_budget"));
    assert!(values.contains_key("budget_duration"));
    assert!(values.contains_key("budget_reset_at"));
}
