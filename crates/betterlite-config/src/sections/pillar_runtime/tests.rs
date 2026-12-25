#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::includes::load_file;

const VARIABLES: [(&str, &str); 9] = [
    ("PILLAR_API_KEY", "private-pillar-value"),
    ("PILLAR_API_BASE", "https://scanner.example/"),
    ("PILLAR_ON_FLAGGED_ACTION", "mask"),
    ("PILLAR_FALLBACK_ON_ERROR", "block"),
    ("PILLAR_TIMEOUT", "not a number"),
    ("PILLAR_ASYNC", "Y"),
    ("PILLAR_PERSIST", " 0 "),
    ("PILLAR_INCLUDE_SCANNERS", "n"),
    ("PILLAR_INCLUDE_EVIDENCE", "invalid"),
];

fn load(lookup: BTreeMap<String, String>) -> Settings {
    load_file(
        &ConfigLoader { lookup },
        "tests/fixtures/includes/included_models.yaml",
    )
    .unwrap()
    .sections
    .pillar_runtime
}

#[test]
fn raw_settings_hide_the_key() {
    let settings = load(BTreeMap::from(
        VARIABLES.map(|(key, value)| (key.to_owned(), value.to_owned())),
    ));
    assert!(!format!("{settings:?}").contains("private-pillar-value"));
    assert_eq!(
        settings.api_key.unwrap().expose_secret(),
        "private-pillar-value"
    );
    assert_eq!(
        settings.api_base.as_deref(),
        Some("https://scanner.example/")
    );
    assert_eq!(settings.on_flagged_action.as_deref(), Some("mask"));
    assert_eq!(settings.fallback_on_error.as_deref(), Some("block"));
    assert_eq!(settings.timeout.as_deref(), Some("not a number"));
    assert_eq!(settings.async_mode.as_deref(), Some("Y"));
    assert_eq!(settings.persist_session.as_deref(), Some(" 0 "));
    assert_eq!(settings.include_scanners.as_deref(), Some("n"));
    assert_eq!(settings.include_evidence.as_deref(), Some("invalid"));
}

#[rstest]
#[case::absent(BTreeMap::new())]
#[case::empty(BTreeMap::from(VARIABLES.map(|(name, _)| (name.to_owned(), String::new()))))]
fn no_environment_defaults(#[case] environment: BTreeMap<String, String>) {
    let settings = load(environment);
    assert!(settings.api_key.is_none());
    assert!(settings.api_base.is_none());
    assert!(settings.on_flagged_action.is_none());
    assert!(settings.fallback_on_error.is_none());
    assert!(settings.timeout.is_none());
    assert!(settings.async_mode.is_none());
    assert!(settings.persist_session.is_none());
    assert!(settings.include_scanners.is_none());
    assert!(settings.include_evidence.is_none());
}

#[test]
fn no_yaml_section() {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    assert!(matches!(
        loader.load("pillar_runtime:\n  api_key: unexpected\n"),
        Err(ConfigError::Unsupported { .. })
    ));
}
