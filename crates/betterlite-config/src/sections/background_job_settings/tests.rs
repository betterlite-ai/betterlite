#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::background_job_settings::Settings;

const SHIPPED_VALUES: &str = "\
general_settings:
  proxy_budget_rescheduler_min_time: 60
  proxy_budget_rescheduler_max_time: 64
  proxy_batch_write_at: 1
  disable_reset_budget: true
";

const RESET_FLAG_SOURCE: &str = "\
general_settings:
  disable_reset_budget: os.environ/DISABLE_RESET_BUDGET
";

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.background_job_settings)
}

fn loaded(source: &str, variables: &[(&str, &str)]) -> Settings {
    load(source, variables).unwrap()
}

#[rstest]
#[case::no_document("")]
#[case::empty_general_settings("general_settings: {}\n")]
#[case::no_background_job_keys("general_settings:\n  master_key: sk-test\n")]
fn absent_keys_are_none(#[case] source: &str) {
    assert_eq!(loaded(source, &[]), Settings::default());
}

#[rstest]
#[case::minimum_time(
    "proxy_budget_rescheduler_min_time: 60",
    Settings {
        proxy_budget_rescheduler_min_time: Some(60),
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
    }
)]
#[case::maximum_time(
    "proxy_budget_rescheduler_max_time: 64",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: Some(64),
        proxy_batch_write_at: None,
        disable_reset_budget: None,
    }
)]
#[case::batch_write_at(
    "proxy_batch_write_at: 1",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: Some(1),
        disable_reset_budget: None,
    }
)]
#[case::disable_reset_budget(
    "disable_reset_budget: true",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: Some(true),
    }
)]
fn each_key_is_read(#[case] setting: &str, #[case] expected: Settings) {
    let source = format!("general_settings:\n  {setting}\n");
    assert_eq!(loaded(&source, &[]), expected);
}

#[rstest]
#[case::minimum_time("proxy_budget_rescheduler_min_time")]
#[case::maximum_time("proxy_budget_rescheduler_max_time")]
#[case::batch_write_at("proxy_batch_write_at")]
#[case::disable_reset_budget("disable_reset_budget")]
fn a_null_value_is_none(#[case] key: &str) {
    let source = format!("general_settings:\n  {key}: null\n");
    assert_eq!(loaded(&source, &[]), Settings::default());
}

#[rstest]
#[case::string_interval("proxy_budget_rescheduler_min_time", "\"60\"")]
#[case::float_interval("proxy_budget_rescheduler_min_time", "60.5")]
#[case::list_interval("proxy_budget_rescheduler_min_time", "[60]")]
#[case::string_maximum("proxy_budget_rescheduler_max_time", "\"64\"")]
#[case::string_batch_write_at("proxy_batch_write_at", "\"1\"")]
#[case::float_batch_write_at("proxy_batch_write_at", "1.5")]
#[case::list_batch_write_at("proxy_batch_write_at", "[1]")]
#[case::string_flag("disable_reset_budget", "\"true\"")]
#[case::float_flag("disable_reset_budget", "1.5")]
#[case::list_flag("disable_reset_budget", "[true]")]
fn a_wrong_typed_value_names_its_field(#[case] key: &str, #[case] value: &str) {
    let source = format!("general_settings:\n  {key}: {value}\n");
    let error = load(&source, &[]).unwrap_err();
    assert_eq!(error.category(), "invalid_scalar");
    assert!(
        error
            .to_string()
            .contains(&format!("general_settings.{key}")),
        "{error}"
    );
}

// LiteLLM resolves the os.environ/ reference before the switch reads the flag, so the shared parser reads the variable's text
#[rstest]
#[case::true_value("true", Some(true))]
#[case::yes_is_true("yes", Some(true))]
#[case::false_value("false", Some(false))]
#[case::empty_value("", None)]
fn an_environment_reference_flag_is_read(#[case] text: &str, #[case] expected: Option<bool>) {
    let settings = loaded(RESET_FLAG_SOURCE, &[("DISABLE_RESET_BUDGET", text)]);
    assert_eq!(settings.disable_reset_budget, expected);
}

#[test]
fn an_unreadable_environment_reference_names_the_variable() {
    let error = load(RESET_FLAG_SOURCE, &[("DISABLE_RESET_BUDGET", "perhaps")]).unwrap_err();
    assert_eq!(error.category(), "environment");
    assert!(
        error.to_string().contains("DISABLE_RESET_BUDGET"),
        "{error}"
    );
}

#[test]
fn an_unset_environment_reference_names_the_variable() {
    let error = load(RESET_FLAG_SOURCE, &[]).unwrap_err();
    assert_eq!(error.category(), "missing_environment");
    assert!(
        error.to_string().contains("DISABLE_RESET_BUDGET"),
        "{error}"
    );
}

#[test]
fn the_shipped_timing_values_load_without_unsupported_keys() {
    assert_eq!(
        loaded(SHIPPED_VALUES, &[]),
        Settings {
            proxy_budget_rescheduler_min_time: Some(60),
            proxy_budget_rescheduler_max_time: Some(64),
            proxy_batch_write_at: Some(1),
            disable_reset_budget: Some(true),
        }
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/background-job-settings-*")] path: PathBuf,
) {
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let source = fs::read_to_string(path).unwrap();
    let settings = loaded(&source, &[]);
    if name.contains("null") {
        assert_eq!(settings, Settings::default());
    } else {
        assert_eq!(
            settings,
            Settings {
                proxy_budget_rescheduler_min_time: Some(60),
                proxy_budget_rescheduler_max_time: Some(64),
                proxy_batch_write_at: Some(1),
                disable_reset_budget: Some(false),
            }
        );
    }
}
