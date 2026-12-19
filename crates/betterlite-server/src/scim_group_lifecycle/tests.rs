#![cfg(test)]

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::scim_role_settings::Settings;
use std::collections::BTreeMap;

#[test]
fn scim_settings_are_registered() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let defaults = loader.load("").unwrap().sections.scim_role_settings;
    assert!(defaults.scim_upsert_user);
    assert_eq!(defaults, Settings::default());
    let config = loader
        .load("litellm_settings: {scim_upsert_user: false, scim_admin_group: Owners}")
        .unwrap();
    let settings = config.sections.scim_role_settings;
    assert!(!settings.scim_upsert_user);
    assert_eq!(settings.scim_admin_group.as_deref(), Some("Owners"));
    let error = loader
        .load("litellm_settings: {scim_upsert_user: false, scim_other: 1}")
        .unwrap_err();
    assert!(
        matches!(error,ConfigError::Unsupported {paths} if paths == ["litellm_settings.scim_other"])
    );
}
