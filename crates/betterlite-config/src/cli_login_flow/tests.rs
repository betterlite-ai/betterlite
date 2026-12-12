#![cfg(test)]

use super::Settings;
use crate::loader::ConfigLoader;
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
    let settings = Settings::load(&config, &store).unwrap();
    assert_eq!(settings.complete_uri, enabled);
    assert_eq!(settings.use_x_forwarded_for, enabled);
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
