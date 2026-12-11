#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::background_job_settings::Settings;
use crate::sections::settings::JsonValue;

const SHIPPED_VALUES: &str = "\
general_settings:
  proxy_budget_rescheduler_min_time: 60
  proxy_budget_rescheduler_max_time: 64
  proxy_batch_write_at: 1
  disable_reset_budget: true
";

const RELOAD_VALUES: &str = "\
general_settings:
  disable_model_info_refresh: true
  spend_report_frequency: \"7d\"
  proxy_config_reload_interval_seconds: 45
";

const RESET_FLAG_SOURCE: &str = "\
general_settings:
  disable_reset_budget: os.environ/DISABLE_RESET_BUDGET
";

const MODEL_INFO_FLAG_SOURCE: &str = "\
general_settings:
  disable_model_info_refresh: os.environ/DISABLE_MODEL_INFO_REFRESH
";

const FREQUENCY_SOURCE: &str = "\
general_settings:
  spend_report_frequency: os.environ/SPEND_REPORT_FREQUENCY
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
        disable_model_info_refresh: None,
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::maximum_time(
    "proxy_budget_rescheduler_max_time: 64",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: Some(64),
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::batch_write_at(
    "proxy_batch_write_at: 1",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: Some(1),
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::disable_reset_budget(
    "disable_reset_budget: true",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: Some(true),
        disable_model_info_refresh: None,
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::disable_model_info_refresh(
    "disable_model_info_refresh: true",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: Some(true),
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::refresh_enabled(
    "disable_model_info_refresh: false",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: Some(false),
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::zero_day_frequency(
    "spend_report_frequency: \"0d\"",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: Some("0d".to_owned()),
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::unreadable_frequency(
    "spend_report_frequency: weekly",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: Some("weekly".to_owned()),
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::empty_frequency(
    "spend_report_frequency: \"\"",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: Some(String::new()),
        proxy_config_reload_interval_seconds: None,
    }
)]
#[case::string_reload_interval(
    "proxy_config_reload_interval_seconds: \"45\"",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: Some(JsonValue::from("45")),
    }
)]
#[case::negative_reload_interval(
    "proxy_config_reload_interval_seconds: -5",
    Settings {
        proxy_budget_rescheduler_min_time: None,
        proxy_budget_rescheduler_max_time: None,
        proxy_batch_write_at: None,
        disable_reset_budget: None,
        disable_model_info_refresh: None,
        spend_report_frequency: None,
        proxy_config_reload_interval_seconds: Some(JsonValue::from(-5_i32)),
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
#[case::disable_model_info_refresh("disable_model_info_refresh")]
#[case::spend_report_frequency("spend_report_frequency")]
#[case::reload_interval("proxy_config_reload_interval_seconds")]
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
#[case::string_model_info_refresh("disable_model_info_refresh", "\"true\"")]
#[case::float_model_info_refresh("disable_model_info_refresh", "1.5")]
#[case::list_model_info_refresh("disable_model_info_refresh", "[true]")]
#[case::numeric_spend_report_frequency("spend_report_frequency", "7")]
#[case::boolean_spend_report_frequency("spend_report_frequency", "true")]
#[case::list_spend_report_frequency("spend_report_frequency", "[7]")]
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

#[rstest]
#[case::true_value("true", Some(true))]
#[case::yes_is_true("yes", Some(true))]
#[case::false_value("false", Some(false))]
#[case::empty_value("", None)]
fn an_environment_reference_model_info_flag_is_read(
    #[case] text: &str,
    #[case] expected: Option<bool>,
) {
    let settings = loaded(
        MODEL_INFO_FLAG_SOURCE,
        &[("DISABLE_MODEL_INFO_REFRESH", text)],
    );
    assert_eq!(settings.disable_model_info_refresh, expected);
}

#[test]
fn an_environment_reference_spend_report_frequency_is_read() {
    let settings = loaded(FREQUENCY_SOURCE, &[("SPEND_REPORT_FREQUENCY", "30d")]);
    assert_eq!(settings.spend_report_frequency.as_deref(), Some("30d"));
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
fn an_unset_environment_reference_model_info_flag_names_the_variable() {
    let error = load(MODEL_INFO_FLAG_SOURCE, &[]).unwrap_err();
    assert_eq!(error.category(), "missing_environment");
    assert!(
        error.to_string().contains("DISABLE_MODEL_INFO_REFRESH"),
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
            disable_model_info_refresh: None,
            spend_report_frequency: None,
            proxy_config_reload_interval_seconds: None,
        }
    );
}

#[test]
fn the_reload_values_load_without_unsupported_keys() {
    assert_eq!(
        loaded(RELOAD_VALUES, &[]),
        Settings {
            proxy_budget_rescheduler_min_time: None,
            proxy_budget_rescheduler_max_time: None,
            proxy_batch_write_at: None,
            disable_reset_budget: None,
            disable_model_info_refresh: Some(true),
            spend_report_frequency: Some("7d".to_owned()),
            proxy_config_reload_interval_seconds: Some(JsonValue::from(45_i32)),
        }
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/background-job-*")] path: PathBuf,
) {
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let source = fs::read_to_string(path).unwrap();
    let settings = loaded(&source, &[]);
    if name.contains("null") {
        assert_eq!(settings, Settings::default());
    } else if name.contains("reload") {
        assert_eq!(
            settings,
            Settings {
                proxy_budget_rescheduler_min_time: None,
                proxy_budget_rescheduler_max_time: None,
                proxy_batch_write_at: None,
                disable_reset_budget: None,
                disable_model_info_refresh: Some(true),
                spend_report_frequency: Some("7d".to_owned()),
                proxy_config_reload_interval_seconds: Some(JsonValue::from(45_i32)),
            }
        );
    } else {
        assert_eq!(
            settings,
            Settings {
                proxy_budget_rescheduler_min_time: Some(60),
                proxy_budget_rescheduler_max_time: Some(64),
                proxy_batch_write_at: Some(1),
                disable_reset_budget: Some(false),
                disable_model_info_refresh: None,
                spend_report_frequency: None,
                proxy_config_reload_interval_seconds: None,
            }
        );
    }
}
