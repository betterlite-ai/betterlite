#![cfg(test)]

mod boundaries;
pub(crate) mod fixtures;
mod postgres;
mod probe;
mod restoration;
use super::{PATH, error::RouteError, router};
use crate::db_settings_reload::ports::SecretManagerSelection as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::enums::AuditAction;
use fixtures::{Fixture, request};
use rstest::rstest;
use std::sync::atomic::Ordering;

#[test]
fn fresh_fixture_starts_without_a_manager() {
    let fixture = Fixture::new();
    let runtime = fixture.state.runtime.lock().unwrap();
    assert!(runtime.control.active_manager().is_none());
    assert!(runtime.control.cyberark_client().is_none());
}

#[test]
fn route_error_debug_prints_only_the_detail() {
    let error = RouteError::Address;
    assert_eq!(format!("{error:?}"), "CyberArk API Base is required");
}

#[tokio::test]
async fn delete_null_row_audits_without_before() {
    let fixture = Fixture::new();
    *fixture.store.row.lock().unwrap() = Some(JsonValue::Null);
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    let audits = fixture.audit.0.lock().unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].action, AuditAction::Deleted);
    assert_eq!(
        audits[0].before_value,
        Some(JsonValue::String(r#"{"config":{}}"#.to_owned()))
    );
}

#[tokio::test]
async fn edits_preserve_clear_encrypt_and_restore_boot() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"cyberark_api_key":"new-secret","cyberark_account":"edited"}"#
        )
        .await
        .0,
        200
    );
    assert_eq!(
        request(
            &app,
            "POST",
            PATH,
            r#"{"cyberark_api_key":null,"cyberark_username":""}"#
        )
        .await
        .0,
        200
    );
    let encrypted = fixture.store.row.lock().unwrap().clone().unwrap();
    assert!(!encrypted.to_string().contains("new-secret"));
    assert_eq!(fixture.values()["CYBERARK_ACCOUNT"], "edited");
    assert!(!fixture.values().contains_key("CYBERARK_USERNAME"));
    assert_eq!(
        fixture
            .state
            .runtime
            .lock()
            .unwrap()
            .marker
            .cyberark_last_config,
        Some(encrypted)
    );
    let (status, read) = request(&app, "GET", PATH, "").await;
    assert_eq!(status, 200);
    assert_eq!(read["config_type"], "cyberark");
    assert_eq!(read["values"]["cyberark_account"], "edited");
    assert_ne!(read["values"]["cyberark_api_key"], "new-secret");
    assert_eq!(read["values"].as_object().unwrap().len(), 3);
    assert_eq!(
        read["field_schema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        8
    );
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert_eq!(fixture.values()["CYBERARK_API_KEY"], "boot-secret");
    assert_eq!(fixture.values()["CYBERARK_ACCOUNT"], "boot-account");
    assert_eq!(fixture.values()["CYBERARK_USERNAME"], "boot-user");
    let runtime = fixture.state.runtime.lock().unwrap();
    assert!(runtime.marker.cyberark_last_config.is_none());
    assert_eq!(
        runtime
            .control
            .cyberark_client()
            .unwrap()
            .settings()
            .account,
        "boot-account"
    );
    drop(runtime);
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    let audits = fixture.audit.0.lock().unwrap();
    assert_eq!(audits.len(), 3);
    assert_eq!(audits[0].action, AuditAction::Created);
    assert_eq!(audits[1].action, AuditAction::Updated);
    assert_eq!(audits[2].action, AuditAction::Deleted);
    assert_eq!(audits[0].id, "audit-id");
    assert_eq!(
        audits[0].updated_at.to_rfc3339(),
        "2026-01-01T00:00:00+00:00"
    );
    assert_eq!(audits[0].changed_by.as_deref(), Some("operator"));
    assert!(
        !audits[0]
            .updated_values
            .as_ref()
            .unwrap()
            .to_string()
            .contains("new-secret")
    );
    assert!(
        audits[0]
            .updated_values
            .as_ref()
            .unwrap()
            .to_string()
            .contains("***REDACTED***")
    );
}

#[rstest]
#[case::storage(false)]
#[case::encryption(true)]
#[tokio::test]
async fn persistence_failure_restores_runtime(#[case] encryption: bool) {
    let mut fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 200);
    let stored = fixture.store.row.lock().unwrap().clone();
    if encryption {
        fixture.state.cipher = fixtures::cipher(None);
    } else {
        fixture.store.fail.store(true, Ordering::SeqCst);
    }
    let (status, reply) = request(
        &router(fixture.state.clone()),
        "POST",
        PATH,
        r#"{"cyberark_api_key":"failed-secret"}"#,
    )
    .await;
    assert_eq!(status, 500);
    assert_eq!(reply["detail"], "Failed to persist CyberArk configuration");
    assert_eq!(*fixture.store.row.lock().unwrap(), stored);
    let runtime = fixture.state.runtime.lock().unwrap();
    assert_eq!(runtime.marker.cyberark_last_config, stored);
    let client = runtime.control.cyberark_client().unwrap();
    assert_eq!(client.settings().account, "boot-account");
    drop(runtime);
    assert_eq!(fixture.values()["CYBERARK_API_KEY"], "boot-secret");
    assert_eq!(fixture.audit.0.lock().unwrap().len(), 1);
    assert_eq!(fixture.initializations.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn initialization_failure_restores_only_environment() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(
        request(&app, "POST", PATH, r#"{"refresh_interval":"invalid"}"#)
            .await
            .0,
        500
    );
    assert_eq!(fixture.values()["CYBERARK_API_KEY"], "boot-secret");
    assert!(!fixture.values().contains_key("CYBERARK_REFRESH_INTERVAL"));
    assert!(fixture.store.row.lock().unwrap().is_none());
    assert!(fixture.audit.0.lock().unwrap().is_empty());
    assert_eq!(fixture.initializations.lock().unwrap().len(), 1);
}

#[rstest]
#[case::missing(None, 200, AuditAction::Created)]
#[case::null(Some("null"), 200, AuditAction::Updated)]
#[case::empty(Some("{}"), 400, AuditAction::Created)]
#[case::sparse(
    Some(r#"{"cyberark_api_base":"https://stored"}"#),
    400,
    AuditAction::Created
)]
#[tokio::test]
async fn stored_row_controls_fallback(
    #[case] row: Option<&str>,
    #[case] status: u16,
    #[case] action: AuditAction,
) {
    let fixture = Fixture::new();
    *fixture.store.row.lock().unwrap() = row.map(|text| serde_json::from_str(text).unwrap());
    let app = router(fixture.state.clone());
    let (_, read) = request(&app, "GET", PATH, "").await;
    if row.is_none() || row == Some("null") {
        assert_eq!(read["values"].as_object().unwrap().len(), 8);
        assert!(read["values"]["client_key"].is_null());
    }
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, status);
    if status == 200 {
        assert_eq!(fixture.audit.0.lock().unwrap()[0].action, action);
    }
}

#[tokio::test]
async fn delete_bad_row_and_missing_row_restore_boot() {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(
        request(&app, "POST", PATH, r#"{"cyberark_api_key":"edited"}"#)
            .await
            .0,
        200
    );
    *fixture.store.row.lock().unwrap() = Some(JsonValue::Bool(true));
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert_eq!(
        fixture.audit.0.lock().unwrap()[1].before_value,
        Some(JsonValue::String(r#"{"config":{}}"#.to_owned()))
    );
    fixture
        .state
        .runtime
        .lock()
        .unwrap()
        .environment
        .overlay
        .insert("CYBERARK_ACCOUNT".to_owned(), Some("changed".to_owned()));
    assert_eq!(request(&app, "DELETE", PATH, "").await.0, 200);
    assert_eq!(fixture.values()["CYBERARK_ACCOUNT"], "boot-account");
    assert_eq!(fixture.audit.0.lock().unwrap().len(), 2);
}
