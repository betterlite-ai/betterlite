use betterlite_server_base::audit_events::enums::AuditAction;

use super::support::{audit_block, config_from_str, harness, identity, ip_array};
use crate::allowed_ip_routes::error::AllowedIpError;
use crate::allowed_ip_routes::overlay::ConfigOverlayPortError;
use crate::allowed_ip_routes::service::{RuntimeEdit, edit_allowed_ip};

#[tokio::test]
async fn add_rejects_an_exact_duplicate_without_loading_config() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]);
    let error = edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(error, AllowedIpError::Duplicate));
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
    assert_eq!(harness.saved(), None);
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn add_accepts_a_different_string_and_persists_it() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#);
    edit_allowed_ip(&harness.state, "10.0.0.10", &identity(), RuntimeEdit::Add)
        .await
        .unwrap();
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.10"]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1","10.0.0.10"]}}"#
        ))
    );
    let records = harness.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].action, AuditAction::Updated);
    assert_eq!(records[0].before, audit_block(&["10.0.0.1"]));
    assert_eq!(records[0].after, audit_block(&["10.0.0.1", "10.0.0.10"]));
    assert_eq!(records[0].changed_by.as_deref(), Some("user-1"));
}

#[tokio::test]
async fn add_keeps_an_ip_the_persisted_list_already_holds() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.9"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#);
    edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Add)
        .await
        .unwrap();
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.9", "10.0.0.1"]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#
        ))
    );
    let records = harness.records();
    assert_eq!(records[0].before, audit_block(&["10.0.0.1"]));
    assert_eq!(records[0].after, audit_block(&["10.0.0.1"]));
}

#[tokio::test]
async fn add_creates_the_missing_general_settings_containers() {
    let harness = harness().with_persisted("{}");
    edit_allowed_ip(&harness.state, "not-an-ip", &identity(), RuntimeEdit::Add)
        .await
        .unwrap();
    assert_eq!(harness.runtime(), ip_array(&["not-an-ip"]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["not-an-ip"]}}"#
        ))
    );
    let records = harness.records();
    assert_eq!(records[0].before, audit_block(&[]));
    assert_eq!(records[0].after, audit_block(&["not-an-ip"]));
}

#[tokio::test]
async fn add_mutates_runtime_before_the_storage_guard() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted("{}")
        .without_storage();
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(error, AllowedIpError::StorageDisabled));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.saved(), None);
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn add_requires_a_database_before_the_duplicate_check() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]).without_database();
    let error = edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(error, AllowedIpError::Internal));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
    assert_eq!(harness.reloads(), 0);
}

#[tokio::test]
async fn add_config_owned_rejection_precedes_the_persisted_load() {
    let harness = harness()
        .with_yaml(r#"{"allowed_ips":["10.0.0.1"]}"#)
        .with_stored_ips(&["10.0.0.5"])
        .with_persisted("{}");
    let error = edit_allowed_ip(&harness.state, "10.0.0.9", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    let AllowedIpError::ConfigOwned(owned) = error else {
        panic!("the runtime assignment must be rejected by the config file");
    };
    assert_eq!(owned.key, "allowed_ips");
    assert!(owned.shadows_db_value);
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn reload_database_unavailable_keeps_the_added_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::DatabaseUnavailable);
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::DatabaseUnavailable)
    ));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.saved(), None);
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn reload_failure_keeps_the_added_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::Reload);
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::Reload)
    ));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.saved(), None);
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn save_database_unavailable_keeps_the_added_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_save(ConfigOverlayPortError::DatabaseUnavailable);
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::DatabaseUnavailable)
    ));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1","10.0.0.2"]}}"#
        ))
    );
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn save_failure_keeps_the_added_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_save(ConfigOverlayPortError::Reload);
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Add)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::Reload)
    ));
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1", "10.0.0.2"]));
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn delete_answers_not_found_when_the_ip_is_absent() {
    let harness = harness().with_stored_ips(&["10.0.0.1"]);
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap_err();
    assert!(matches!(error, AllowedIpError::NotFound));
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
    assert_eq!(harness.saved(), None);
}

#[tokio::test]
async fn delete_answers_not_found_when_no_list_is_stored() {
    let harness = harness();
    let error = edit_allowed_ip(&harness.state, "10.0.0.2", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap_err();
    assert!(matches!(error, AllowedIpError::NotFound));
    assert_eq!(harness.reloads(), 0);
}

#[tokio::test]
async fn delete_removes_every_runtime_occurrence_and_only_the_first_persisted_one() {
    let stored = r#"["10.0.0.1","10.0.0.1","10.0.0.2"]"#;
    let harness = harness()
        .with_stored_ips(&["10.0.0.1", "10.0.0.1", "10.0.0.2"])
        .with_persisted(&format!(
            r#"{{"general_settings":{{"allowed_ips":{stored}}}}}"#
        ));
    edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap();
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.2"]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":["10.0.0.1","10.0.0.2"]}}"#
        ))
    );
    let records = harness.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].action, AuditAction::Deleted);
    assert_eq!(
        records[0].before,
        audit_block(&["10.0.0.1", "10.0.0.1", "10.0.0.2"])
    );
    assert_eq!(records[0].after, audit_block(&["10.0.0.1", "10.0.0.2"]));
}

#[tokio::test]
async fn delete_ignores_the_storage_guard_and_the_database() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .without_storage()
        .without_database();
    edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap();
    assert_eq!(harness.runtime(), ip_array(&[]));
    assert_eq!(
        harness.saved(),
        Some(config_from_str(
            r#"{"general_settings":{"allowed_ips":[]}}"#
        ))
    );
}

#[tokio::test]
async fn delete_config_owned_rejection_keeps_the_runtime_list() {
    let harness = harness().with_yaml(r#"{"allowed_ips":["10.0.0.1"]}"#);
    let error = edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap_err();
    let AllowedIpError::ConfigOwned(owned) = error else {
        panic!("the runtime assignment must be rejected by the config file");
    };
    assert!(!owned.shadows_db_value);
    assert_eq!(harness.reloads(), 0);
    assert_eq!(harness.runtime(), ip_array(&["10.0.0.1"]));
}

#[tokio::test]
async fn reload_database_unavailable_keeps_the_deleted_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::DatabaseUnavailable);
    let error = edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::DatabaseUnavailable)
    ));
    assert_eq!(harness.runtime(), ip_array(&[]));
    assert_eq!(harness.saved(), None);
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn reload_failure_keeps_the_deleted_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_reload(ConfigOverlayPortError::Reload);
    let error = edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::Reload)
    ));
    assert_eq!(harness.runtime(), ip_array(&[]));
    assert_eq!(harness.saved(), None);
    assert_eq!(harness.records(), Vec::new());
}

#[tokio::test]
async fn save_failure_keeps_the_deleted_runtime_value() {
    let harness = harness()
        .with_stored_ips(&["10.0.0.1"])
        .with_persisted(r#"{"general_settings":{"allowed_ips":["10.0.0.1"]}}"#)
        .failing_save(ConfigOverlayPortError::DatabaseUnavailable);
    let error = edit_allowed_ip(&harness.state, "10.0.0.1", &identity(), RuntimeEdit::Delete)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AllowedIpError::ConfigOverlay(ConfigOverlayPortError::DatabaseUnavailable)
    ));
    assert_eq!(harness.runtime(), ip_array(&[]));
    assert_eq!(harness.records(), Vec::new());
}
