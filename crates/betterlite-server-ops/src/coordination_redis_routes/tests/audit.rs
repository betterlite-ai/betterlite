use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use chrono::DateTime;
use secrecy::ExposeSecret as _;

use super::support::{
    FakeDatabase, FakeSettings, Harness, HarnessParts, HarnessSwitch, ProbePlan, REDACTED, admin,
    audit_entry, json, json_object, keyed_principal, post, save_body,
};
use crate::coordination_redis_routes::audit::{
    AuditAdmission, COORDINATION_REDIS_OBJECT_ID, CoordinationRedisAuditEntry, pending_record,
};

fn now() -> DateTime<chrono::FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00").unwrap()
}

fn entry(header: Option<&str>, user_id: Option<&str>) -> CoordinationRedisAuditEntry {
    CoordinationRedisAuditEntry {
        action: AuditAction::Updated,
        litellm_changed_by: header.map(str::to_owned),
        user_id: user_id.map(str::to_owned),
        api_key: None,
        before_value: "{\"settings\":{}}".to_owned(),
        updated_values: "{\"settings\":{}}".to_owned(),
    }
}

fn settings() -> JsonValue {
    json!({"host": "redis-new", "password": "new-secret"})
}

#[test]
fn the_changed_by_header_wins_over_the_caller_user_id() {
    let record = pending_record(
        &entry(Some("header-user"), Some("caller-user")),
        now(),
        "id".to_owned(),
    );
    assert_eq!(record.changed_by.as_deref(), Some("header-user"));
}

#[test]
fn the_caller_user_id_is_the_fallback_changed_by() {
    let record = pending_record(&entry(None, Some("caller-user")), now(), "id".to_owned());
    assert_eq!(record.changed_by.as_deref(), Some("caller-user"));
}

#[test]
fn an_empty_attribution_falls_back_to_the_proxy_admin_name() {
    let record = pending_record(&entry(Some(""), Some("")), now(), "id".to_owned());
    assert_eq!(record.changed_by.as_deref(), Some(LITELLM_PROXY_ADMIN_NAME));
}

#[test]
fn a_missing_attribution_falls_back_to_the_proxy_admin_name() {
    let record = pending_record(&entry(None, None), now(), "id".to_owned());
    assert_eq!(record.changed_by.as_deref(), Some(LITELLM_PROXY_ADMIN_NAME));
}

#[test]
fn the_audit_record_is_a_config_update_for_the_coordination_redis_object() {
    let record = pending_record(&entry(None, None), now(), "audit-1".to_owned());
    assert_eq!(record.id, "audit-1");
    assert_eq!(record.updated_at, now());
    assert_eq!(record.table_name, AuditTable::Config);
    assert_eq!(record.object_id, COORDINATION_REDIS_OBJECT_ID);
    assert_eq!(record.action, AuditAction::Updated);
    assert!(record.changed_by_api_key.is_none());
}

#[tokio::test]
async fn the_route_passes_the_changed_by_header_into_the_audit_entry() {
    let harness = Harness::start(HarnessParts::default());
    let body = save_body(settings());
    let (status, _answer) = post(
        &harness,
        admin(),
        Some(&body),
        &[("litellm-changed-by", "header-user")],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    let entry = audit_entry(&entries);
    assert_eq!(entry.litellm_changed_by.as_deref(), Some("header-user"));
    assert!(entry.user_id.is_none());
    let record = pending_record(entry, now(), "id".to_owned());
    assert_eq!(record.changed_by.as_deref(), Some("header-user"));
}

#[tokio::test]
async fn the_route_passes_the_callers_user_id_and_key_into_the_audit_entry() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _answer) = post(
        &harness,
        keyed_principal("user-1"),
        Some(&save_body(settings())),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    let entry = audit_entry(&entries);
    assert_eq!(entry.user_id.as_deref(), Some("user-1"));
    assert!(entry.api_key.is_some());
    let record = pending_record(entry, now(), "id".to_owned());
    assert_eq!(record.changed_by.as_deref(), Some("user-1"));
    assert!(record.changed_by_api_key.is_some());
}

#[tokio::test]
async fn the_audit_text_masks_every_before_and_after_value() {
    let parts = HarnessParts {
        settings: FakeSettings::default(),
        database: Some(FakeDatabase::holding(json!({
            "coordination_redis": {"host": "redis-old", "password": "old-secret"}
        }))),
        invalidation_fails: HarnessSwitch(false),
        probe: ProbePlan::Healthy,
        audit_enabled: HarnessSwitch(true),
        audit_admission: AuditAdmission::Accepted,
        store_model_in_db: HarnessSwitch(true),
        cache_is_redis: HarnessSwitch(false),
        environment: BTreeMap::new(),
        general_settings_yaml: BTreeMap::new(),
    };
    let harness = Harness::start(parts);
    let (status, _answer) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    let entry = audit_entry(&entries);
    let before: JsonValue = serde_json::from_str(&entry.before_value).unwrap();
    let after: JsonValue = serde_json::from_str(&entry.updated_values).unwrap();
    let masked = json_object([(
        "settings",
        json_object([
            ("host", JsonValue::from(REDACTED)),
            ("password", JsonValue::from(REDACTED)),
        ]),
    )]);
    assert_eq!(before, masked);
    assert_eq!(after, masked);
    assert!(!entry.before_value.contains("old-secret"));
    assert!(!entry.updated_values.contains("new-secret"));
}

#[tokio::test]
async fn a_save_without_audit_logging_still_saves_but_submits_nothing() {
    let parts = HarnessParts {
        settings: FakeSettings::default(),
        database: Some(FakeDatabase::default()),
        invalidation_fails: HarnessSwitch(false),
        probe: ProbePlan::Healthy,
        audit_enabled: HarnessSwitch(false),
        audit_admission: AuditAdmission::Accepted,
        store_model_in_db: HarnessSwitch(true),
        cache_is_redis: HarnessSwitch(false),
        environment: BTreeMap::new(),
        general_settings_yaml: BTreeMap::new(),
    };
    let harness = Harness::start(parts);
    let (status, _answer) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(harness.audit.taken().is_empty());
    assert_eq!(
        super::support::events(&harness.timeline),
        vec!["read", "write", "invalidate"]
    );
    assert_eq!(harness.database.as_ref().unwrap().written().len(), 1);
}

#[tokio::test]
async fn the_audit_entry_carries_the_callers_key_as_a_secret() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _answer) = post(
        &harness,
        keyed_principal("user-1"),
        Some(&save_body(settings())),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let entries = harness.audit.taken();
    let entry = audit_entry(&entries);
    let secret = entry.api_key.as_ref().unwrap();
    // The key view hashes the presented token, so the stored value is never the raw secret.
    assert_ne!(secret.expose_secret(), "sk-hashed-value");
    assert!(!secret.expose_secret().is_empty());
}
