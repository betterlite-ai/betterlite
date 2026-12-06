use std::collections::BTreeMap;
use std::sync::Mutex;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::enums::AuditAction;
use serde_json::json;

use super::support::{
    FakeDatabase, Harness, HarnessParts, HarnessSwitch, REDACTED, admin, audit_entry, events, post,
    save_body, timeline,
};
use crate::coordination_redis_routes::audit::AuditAdmission;
use crate::coordination_redis_routes::settings::SettingsFailure;

const NO_DATABASE: &str = "Database not connected. Please connect a database.";

const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";

fn settings() -> JsonValue {
    json!({"host": "redis-new", "port": 6380, "password": "new-secret"})
}

fn database_holding(row: JsonValue) -> FakeDatabase {
    FakeDatabase::holding(row)
}

#[tokio::test]
async fn a_save_without_a_database_is_a_500_and_reads_no_settings() {
    let mut parts = HarnessParts::default();
    parts.database = None;
    parts.settings.current = Err(SettingsFailure::Database("settings were read".to_owned()));
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["detail"]["error"], NO_DATABASE);
}

#[tokio::test]
async fn a_save_without_store_model_in_db_is_a_500_and_reads_no_settings() {
    let mut parts = HarnessParts::default();
    parts.store_model_in_db = HarnessSwitch(false);
    parts.settings.current = Err(SettingsFailure::Database("settings were read".to_owned()));
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["detail"]["error"], STORAGE_DISABLED);
}

#[tokio::test]
async fn the_database_guard_runs_before_the_storage_guard() {
    let mut parts = HarnessParts::default();
    parts.database = None;
    parts.store_model_in_db = HarnessSwitch(false);
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["detail"]["error"], NO_DATABASE);
}

#[tokio::test]
async fn a_save_replaces_only_the_coordination_redis_block() {
    let mut parts = HarnessParts::default();
    parts.database = Some(database_holding(json!({
        "log": "error",
        "num_retries": 2,
        "coordination_redis": {"host": "redis-old"},
    })));
    let harness = Harness::start(parts);
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let written = harness.database.as_ref().unwrap().written();
    assert_eq!(written.len(), 1);
    assert_eq!(
        written[0],
        json!({
            "log": "error",
            "num_retries": 2,
            "coordination_redis": settings(),
        })
    );
}

#[tokio::test]
async fn a_save_creates_the_general_settings_row_when_absent() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let written = harness.database.as_ref().unwrap().written();
    assert_eq!(written[0], json!({"coordination_redis": settings()}));
}

#[tokio::test]
async fn a_save_does_not_retain_omitted_redis_fields() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(json!({
        "host": "redis-old",
        "port": 6379,
        "username": "old-user",
    })));
    parts.database = Some(database_holding(json!({
        "coordination_redis": {"host": "redis-old", "port": 6379, "username": "old-user"},
    })));
    let harness = Harness::start(parts);
    let body = save_body(json!({"host": "redis-new"}));
    let (status, _answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let written = harness.database.as_ref().unwrap().written();
    assert_eq!(
        written[0],
        json!({"coordination_redis": {"host": "redis-new"}})
    );
}

#[tokio::test]
async fn a_redacted_password_falls_back_to_the_saved_value() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(json!({
        "host": "redis-a",
        "password": "old-secret",
    })));
    let harness = Harness::start(parts);
    let body = save_body(json!({"host": "redis-a", "password": REDACTED}));
    let (status, answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let written = harness.database.as_ref().unwrap().written();
    assert_eq!(
        written[0],
        json!({
            "coordination_redis": {"host": "redis-a", "password": "old-secret"},
        })
    );
    assert_eq!(answer["settings"]["password"], REDACTED);
    let text = serde_json::to_string(&answer).unwrap();
    assert!(!text.contains("old-secret"));
}

#[tokio::test]
async fn the_success_answer_names_the_restart_and_masks_credentials() {
    let harness = Harness::start(HarnessParts::default());
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["message"],
        "Coordination Redis settings updated successfully. Restart the proxy to apply them."
    );
    assert_eq!(body["status"], "success");
    assert_eq!(body["settings"]["host"], "redis-new");
    assert_eq!(body["settings"]["port"], 6380);
    assert_eq!(body["settings"]["password"], REDACTED);
    let text = serde_json::to_string(&body).unwrap();
    assert!(!text.contains("new-secret"));
}

#[tokio::test]
async fn a_save_writes_then_invalidates_then_audits() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        events(&harness.timeline),
        vec!["read", "write", "invalidate", "audit"]
    );
    assert_eq!(harness.audit.taken().len(), 1);
}

#[tokio::test]
async fn a_failed_write_returns_500_and_submits_no_audit() {
    let mut parts = HarnessParts::default();
    parts.database = Some(FakeDatabase {
        row: Mutex::new(None),
        writes: Mutex::new(Vec::new()),
        fail_read: false,
        fail_write: true,
        timeline: timeline(),
    });
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error saving coordination Redis settings: the write failed"
    );
    assert_eq!(events(&harness.timeline), vec!["read", "write"]);
    assert!(harness.audit.taken().is_empty());
}

#[tokio::test]
async fn a_failed_invalidation_returns_500_and_submits_no_audit() {
    let mut parts = HarnessParts::default();
    parts.invalidation_fails = HarnessSwitch(true);
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error saving coordination Redis settings: the invalidation failed"
    );
    assert_eq!(
        events(&harness.timeline),
        vec!["read", "write", "invalidate"]
    );
    assert!(harness.audit.taken().is_empty());
    assert_eq!(harness.database.as_ref().unwrap().written().len(), 1);
}

#[tokio::test]
async fn a_failed_general_settings_read_returns_500_before_writing() {
    let mut parts = HarnessParts::default();
    parts.database = Some(FakeDatabase {
        row: Mutex::new(None),
        writes: Mutex::new(Vec::new()),
        fail_read: true,
        fail_write: false,
        timeline: timeline(),
    });
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error reading coordination Redis settings: the read failed"
    );
    assert_eq!(events(&harness.timeline), vec!["read"]);
    assert!(harness.database.as_ref().unwrap().written().is_empty());
    assert!(harness.audit.taken().is_empty());
}

#[tokio::test]
async fn the_audit_action_is_updated_when_a_saved_block_exists() {
    let mut parts = HarnessParts::default();
    parts.database = Some(database_holding(json!({
        "coordination_redis": {"host": "redis-old"},
    })));
    let harness = Harness::start(parts);
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    assert_eq!(audit_entry(&entries).action, AuditAction::Updated);
}

#[tokio::test]
async fn the_audit_action_is_created_when_no_saved_block_exists() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    assert_eq!(audit_entry(&entries).action, AuditAction::Created);
}

#[tokio::test]
async fn the_audit_action_is_created_when_the_saved_block_is_not_a_dictionary() {
    let mut parts = HarnessParts::default();
    parts.database = Some(database_holding(
        json!({"coordination_redis": "not-a-block"}),
    ));
    let harness = Harness::start(parts);
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    assert_eq!(audit_entry(&entries).action, AuditAction::Created);
    assert_eq!(audit_entry(&entries).before_value, "{\"settings\":{}}");
}

#[tokio::test]
async fn a_non_object_general_settings_row_is_a_500_read_failure() {
    let mut parts = HarnessParts::default();
    parts.database = Some(database_holding(json!("text")));
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error reading coordination Redis settings: the general_settings row is not a JSON object"
    );
    assert_eq!(events(&harness.timeline), vec!["read"]);
    assert!(harness.database.as_ref().unwrap().written().is_empty());
    assert!(harness.audit.taken().is_empty());
}

#[tokio::test]
async fn a_save_never_builds_or_disconnects_a_probe_client() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(harness.probe_builds(), 0);
    assert_eq!(harness.probe_disconnects(), 0);
}

#[tokio::test]
async fn a_config_owned_coordination_redis_key_is_rejected_before_the_row_read() {
    let mut parts = HarnessParts::default();
    parts.general_settings_yaml = BTreeMap::from([(
        "coordination_redis".to_owned(),
        json!({"host": "file-redis"}),
    )]);
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["keys"], json!(["coordination_redis"]));
    assert_eq!(body["detail"]["section"], "general_settings");
    assert!(
        body["detail"]["error"]
            .as_str()
            .unwrap()
            .contains("coordination_redis")
    );
    assert!(events(&harness.timeline).is_empty());
    assert!(harness.audit.taken().is_empty());
}

#[tokio::test]
async fn invalid_fields_are_a_400_before_the_row_read() {
    let mut parts = HarnessParts::default();
    parts.settings.validation =
        super::support::ValidationPlan::InvalidFields("['port']".to_owned());
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"]["error"],
        "Invalid coordination_redis settings for fields: ['port']"
    );
    assert!(events(&harness.timeline).is_empty());
    assert!(harness.database.as_ref().unwrap().written().is_empty());
}

#[tokio::test]
async fn a_missing_connection_target_is_a_400() {
    let mut parts = HarnessParts::default();
    parts.settings.validation = super::support::ValidationPlan::MissingTarget;
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(json!({}))), &[]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"]["error"],
        "coordination_redis needs a connection target: set one of host, url, startup_nodes, or sentinel_nodes"
    );
    assert!(harness.database.as_ref().unwrap().written().is_empty());
    assert!(harness.audit.taken().is_empty());
}

#[tokio::test]
async fn a_resolution_failure_is_a_500() {
    let mut parts = HarnessParts::default();
    parts.settings.validation =
        super::support::ValidationPlan::Resolution("the lookup failed".to_owned());
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error validating coordination Redis settings: the lookup failed"
    );
    assert!(harness.database.as_ref().unwrap().written().is_empty());
}

#[tokio::test]
async fn validation_sees_the_merged_settings_not_only_the_new_block() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(json!({
        "host": "redis-a",
        "password": "old-secret",
    })));
    let harness = Harness::start(parts);
    let body = save_body(json!({"password": REDACTED}));
    let (status, _answer) = post(&harness, admin(), Some(&body), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let written = harness.database.as_ref().unwrap().written();
    assert_eq!(
        written[0],
        json!({"coordination_redis": {"password": "old-secret"}})
    );
}

// B065's queue can drop this record; the settings are already saved, so the answer stays success.
#[tokio::test]
async fn a_rejected_audit_admission_still_answers_success() {
    let mut parts = HarnessParts::default();
    parts.audit_admission = AuditAdmission::Rejected;
    let harness = Harness::start(parts);
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "success");
    assert_eq!(harness.database.as_ref().unwrap().written().len(), 1);
}
