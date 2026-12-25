#![cfg(test)]

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::absent("{}", false)]
#[case::nulls(
    "{use_x_forwarded_for: null, allow_cli_sso_verification_uri_complete: null}",
    false
)]
#[case::off(
    "{use_x_forwarded_for: false, allow_cli_sso_verification_uri_complete: false}",
    false
)]
#[case::on(
    "{use_x_forwarded_for: true, allow_cli_sso_verification_uri_complete: true}",
    true
)]
fn loads_flow_settings(#[case] general: &str, #[case] enabled: bool) {
    let store = SettingsStore::from(Section::GeneralSettings);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!("general_settings: {general}\n"))
    .unwrap();
    assert_eq!(config.sections.cli_login_flow.complete_uri, enabled);
    assert_eq!(config.sections.cli_login_flow.use_x_forwarded_for, enabled);
    let settings = Settings::load(&config, &store).unwrap();
    assert_eq!(settings.complete_uri, enabled);
    assert_eq!(settings.use_x_forwarded_for, enabled);
}

#[rstest]
#[case::enabled("true", true)]
#[case::empty_counts_as_unset("", false)]
fn loads_flow_settings_from_environment(#[case] value: &str, #[case] enabled: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("CLI_PREFILL".to_owned(), value.to_owned())]),
    }
    .load("general_settings: {allow_cli_sso_verification_uri_complete: os.environ/CLI_PREFILL}")
    .unwrap();
    assert_eq!(config.sections.cli_login_flow.complete_uri, enabled);
    assert!(!config.sections.cli_login_flow.use_x_forwarded_for);
}

#[test]
fn loads_flow_settings_missing_environment() {
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {allow_cli_sso_verification_uri_complete: os.environ/CLI_PREFILL}")
    .unwrap_err();
    assert!(matches!(
        error,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "CLI_PREFILL"
                && path == "general_settings.allow_cli_sso_verification_uri_complete"
    ));
}

#[test]
fn loads_flow_settings_forwarded_environment_is_rejected() {
    let error = ConfigLoader {
        lookup: BTreeMap::from([("TRUST_FORWARDED".to_owned(), "true".to_owned())]),
    }
    .load("general_settings: {use_x_forwarded_for: os.environ/TRUST_FORWARDED}")
    .unwrap_err();
    assert!(matches!(error, ConfigError::Yaml { .. }));
}

#[test]
fn loads_flow_settings_yaml_wins() {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    let key = "allow_cli_sso_verification_uri_complete";
    store.apply_db_row(
        DbRow::GeneralSettings,
        BTreeMap::from([(key.to_owned(), JsonValue::Bool(true))]),
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "general_settings: {{{key}: false, use_x_forwarded_for: true}}"
    ))
    .unwrap();
    let settings = Settings::load(&config, &store).unwrap();
    assert!(!settings.complete_uri);
    assert!(settings.use_x_forwarded_for);
}

#[test]
fn loads_flow_settings_from_store() {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap();
    let key = "allow_cli_sso_verification_uri_complete";
    store.apply_db_row(
        DbRow::GeneralSettings,
        BTreeMap::from([(key.to_owned(), JsonValue::Bool(true))]),
    );
    let settings = Settings::load(&config, &store).unwrap();
    assert!(settings.complete_uri);
    assert!(!settings.use_x_forwarded_for);
    store.apply_db_row(
        DbRow::GeneralSettings,
        BTreeMap::from([(key.to_owned(), JsonValue::from("yes"))]),
    );
    assert!(
        Settings::load(&config, &store)
            .unwrap_err()
            .to_string()
            .contains(key)
    );
}

#[test]
fn loads_flow_settings_forwarded() {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap();
    store.load_yaml(BTreeMap::from([
        ("use_x_forwarded_for".to_owned(), JsonValue::Bool(true)),
        (
            "allow_cli_sso_verification_uri_complete".to_owned(),
            JsonValue::Null,
        ),
    ]));
    let settings = Settings::load(&config, &store).unwrap();
    assert!(settings.use_x_forwarded_for);
    assert!(!settings.complete_uri);
}
