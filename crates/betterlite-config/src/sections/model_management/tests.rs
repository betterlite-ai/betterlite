#![cfg(test)]

use std::collections::BTreeMap;

use super::{Settings, public_model_groups};
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::settings::JsonValue;

fn load(source: &str) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .model_management)
}

#[test]
fn public_groups_default_none_empty_and_marking() {
    let absent = load("model_list: []\n").unwrap();
    assert_eq!(absent.public_model_groups, None);
    let null = load("litellm_settings:\n  public_model_groups:\n").unwrap();
    assert_eq!(null.public_model_groups, None);
    let empty = load("litellm_settings:\n  public_model_groups: []\n").unwrap();
    assert_eq!(empty.public_model_groups, Some(Vec::new()));
    let listed =
        load("litellm_settings:\n  public_model_groups:\n    - gpt-4o\n    - claude-3\n").unwrap();
    assert_eq!(
        listed.public_model_groups,
        Some(vec!["gpt-4o".to_owned(), "claude-3".to_owned()])
    );
}

#[test]
fn infer_models_default_false_and_true() {
    let absent = load("model_list: []\n").unwrap();
    assert!(!absent.infer_model_from_keys);
    let enabled = load("general_settings:\n  infer_model_from_keys: true\n").unwrap();
    assert!(enabled.infer_model_from_keys);
    let disabled = load("general_settings:\n  infer_model_from_keys: false\n").unwrap();
    assert!(!disabled.infer_model_from_keys);
}

#[test]
fn invalid_typed_settings_fail() {
    let bad_groups = load("litellm_settings:\n  public_model_groups: gpt-4o\n").unwrap_err();
    assert!(bad_groups.to_string().contains("public_model_groups"));
    let bad_members = load("litellm_settings:\n  public_model_groups:\n    - 7\n").unwrap_err();
    assert!(bad_members.to_string().contains("public_model_groups"));
    let bad_flag = load("general_settings:\n  infer_model_from_keys: enabled\n").unwrap_err();
    assert!(bad_flag.to_string().contains("infer_model_from_keys"));
}

#[test]
fn a_stored_group_list_reads_like_the_config_list() {
    let stored: JsonValue = serde_json::from_str(r#"["gpt-4o", "claude"]"#).unwrap();
    assert_eq!(
        public_model_groups(Some(&stored)).unwrap(),
        Some(vec!["gpt-4o".to_owned(), "claude".to_owned()])
    );
    let cleared: JsonValue = serde_json::from_str("null").unwrap();
    assert_eq!(public_model_groups(Some(&cleared)).unwrap(), None);
    let wrong: JsonValue = serde_json::from_str("[7]").unwrap();
    assert!(matches!(
        public_model_groups(Some(&wrong)),
        Err(ConfigError::InvalidScalar { path, .. }) if path == "litellm_settings.public_model_groups"
    ));
}
