#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::finops::cloudzero_settings::CloudZeroSettings;
use secrecy::{ExposeSecret, SecretString};

use super::backend::CloudZeroRunError;
use super::database::logger_settings;

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn stored(
    api_key: Option<&str>,
    connection_id: Option<&str>,
    timezone: Option<&str>,
) -> CloudZeroSettings {
    CloudZeroSettings {
        api_key: api_key.map(SecretString::from),
        connection_id: connection_id.map(str::to_owned),
        timezone: timezone.map(str::to_owned),
    }
}

#[test]
fn stored_values_win_over_the_environment() {
    let settings = logger_settings(
        Some(&stored(
            Some("stored-key"),
            Some("stored-conn"),
            Some("Europe/Berlin"),
        )),
        &environment(&[
            ("CLOUDZERO_API_KEY", "env-key"),
            ("CLOUDZERO_CONNECTION_ID", "env-conn"),
            ("CLOUDZERO_TIMEZONE", "Asia/Tokyo"),
        ]),
    )
    .expect("resolved settings");
    assert_eq!(
        settings.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("stored-key")
    );
    assert_eq!(
        settings
            .connection_id
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("stored-conn")
    );
    assert_eq!(settings.timezone, "Europe/Berlin");
}

#[test]
fn a_row_without_an_api_key_reads_the_environment() {
    let settings = logger_settings(
        Some(&stored(None, None, None)),
        &environment(&[
            ("CLOUDZERO_API_KEY", "env-key"),
            ("CLOUDZERO_CONNECTION_ID", "env-conn"),
            ("CLOUDZERO_TIMEZONE", "Asia/Tokyo"),
        ]),
    )
    .expect("resolved settings");
    assert_eq!(
        settings.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("env-key")
    );
    assert_eq!(
        settings
            .connection_id
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("env-conn")
    );
    assert_eq!(settings.timezone, "Asia/Tokyo");
}

#[test]
fn empty_stored_values_read_the_environment() {
    let settings = logger_settings(
        Some(&stored(Some(""), Some(""), Some(""))),
        &environment(&[
            ("CLOUDZERO_API_KEY", "env-key"),
            ("CLOUDZERO_CONNECTION_ID", "env-conn"),
            ("CLOUDZERO_TIMEZONE", "Asia/Tokyo"),
        ]),
    )
    .expect("resolved settings");
    assert_eq!(
        settings.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("env-key")
    );
    assert_eq!(
        settings
            .connection_id
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("env-conn")
    );
    assert_eq!(settings.timezone, "Asia/Tokyo");
}

#[test]
fn defaults_without_stored_values_or_environment() {
    let settings = logger_settings(None, &BTreeMap::new()).expect("resolved settings");
    assert!(settings.api_key.is_none());
    assert!(settings.connection_id.is_none());
    assert_eq!(settings.timezone, "UTC");
    assert_eq!(settings.interval_minutes, 60);
    assert_eq!(settings.max_fetched_records, 50_000);
}

#[test]
fn an_invalid_number_in_the_environment_is_an_error() {
    let error = logger_settings(
        None,
        &environment(&[("CLOUDZERO_EXPORT_INTERVAL_MINUTES", "soon")]),
    )
    .expect_err("a non-numeric interval fails");
    assert!(matches!(error, CloudZeroRunError::Failed { .. }));
}
