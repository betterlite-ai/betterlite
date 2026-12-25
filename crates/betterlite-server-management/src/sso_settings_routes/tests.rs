#![cfg(test)]
#![cfg_attr(
    test,
    expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "the fixtures write LiteLLM JSON with json! and compare serde_json values"
    )
)]

use std::fs;
use std::path::PathBuf;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use serde_json::json;

use super::decode::{StoredSsoSettingsError, decode_mapping_row, decode_stored_sso_settings};

mod fakes;
mod requests;
mod store;

#[test]
fn decode_stored_sso_settings_keeps_legacy_text_and_skips_falsey_values() {
    let mapping = decode_stored_sso_settings(br#"{"google_client_id":"id"}"#)
        .unwrap()
        .unwrap();
    assert_eq!(mapping.get("google_client_id"), Some(&json!("id")));

    let legacy = json!({"google_client_id": "legacy"}).to_string();
    let row = serde_json::to_string(&JsonValue::String(legacy)).unwrap();
    let decoded = decode_stored_sso_settings(row.as_bytes()).unwrap().unwrap();
    assert_eq!(decoded.get("google_client_id"), Some(&json!("legacy")));

    assert_eq!(decode_stored_sso_settings(b"{}").unwrap(), None);
    assert_eq!(decode_stored_sso_settings(b"null").unwrap(), None);
    assert_eq!(decode_stored_sso_settings(b"\"\"").unwrap(), None);
    assert_eq!(decode_stored_sso_settings(b"[]").unwrap(), None);
    let empty_text = serde_json::to_string(&JsonValue::String(String::from("{}"))).unwrap();
    let empty_mapping = decode_stored_sso_settings(empty_text.as_bytes())
        .unwrap()
        .unwrap();
    assert!(empty_mapping.is_empty());
}

#[test]
fn decode_mapping_row_refuses_json_text() {
    let legacy = json!({"google_client_id": "legacy"}).to_string();
    let row = serde_json::to_string(&JsonValue::String(legacy)).unwrap();
    assert!(matches!(
        decode_mapping_row(row.as_bytes()),
        Err(StoredSsoSettingsError::NotAnObject)
    ));
}

#[rstest]
fn replays_the_stored_sso_settings_corpus(
    #[files("fuzz/corpus/stored_sso_settings/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    drop(decode_stored_sso_settings(&bytes));
}
