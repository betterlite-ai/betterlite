#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use serde_json::Number;

use crate::loader::ConfigLoader;
use crate::sections::user_update::Settings;

#[test]
fn explicit_values_suppress_defaults() {
    let mut values = BTreeMap::from([
        (
            "max_budget".to_owned(),
            JsonData::Number(Number::from(1_i64)),
        ),
        (
            "budget_duration".to_owned(),
            JsonData::String("2h".to_owned()),
        ),
    ]);
    let settings = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  max_internal_user_budget: 20.0\n  internal_user_budget_duration: 1d\n")
    .expect("the settings load")
    .sections
    .user_update;
    settings
        .apply_update_defaults(&mut values, Some("internal_user"), |_duration| {
            Ok::<JsonData, ()>(JsonData::Null)
        })
        .expect("the defaults apply");
    assert_eq!(
        values.get("max_budget"),
        Some(&JsonData::Number(Number::from(1_i64)))
    );
    assert_eq!(
        values.get("budget_duration"),
        Some(&JsonData::String("2h".to_owned()))
    );
    assert_eq!(values.get("budget_reset_at"), None);
}

#[test]
fn settings_default_to_none() {
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings: {}\n")
    .expect("the empty settings load");
    assert_eq!(loaded.sections.user_update, Settings::default());
}

// this corpus replay runs under the gate's replay filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/user-update-*")] path: PathBuf) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let mut values = BTreeMap::new();
    let settings = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .expect("the corpus seed loads")
    .sections
    .user_update;
    assert!(settings.max_internal_user_budget.is_some());
    settings
        .apply_update_defaults(&mut values, Some("internal_user"), |duration| {
            Ok::<JsonData, ()>(JsonData::String(duration.to_owned()))
        })
        .expect("the corpus defaults apply");
    assert!(values.contains_key("max_budget"));
    assert!(values.contains_key("budget_duration"));
    assert!(values.contains_key("budget_reset_at"));
}
