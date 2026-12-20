use std::collections::BTreeMap;

use axum::http::{Method, StatusCode};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::sections::settings::JsonValue;

use super::support::{
    FakeSettings, Harness, HarnessParts, HarnessSwitch, ProbePlan, SETTINGS_PATH, TEST_PATH, admin,
    get, json, post, principal, save_body, send_anonymous, test, viewer,
};
use crate::coordination_redis_routes::audit::AuditAdmission;
use crate::coordination_redis_routes::settings::SettingsFailure;

fn settings() -> JsonValue {
    json!({"host": "redis-a"})
}

#[tokio::test]
async fn viewers_read_settings_but_cannot_write_them() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(settings()));
    let harness = Harness::start(parts);
    let (status, body) = get(&harness, viewer()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["source"], "coordination_redis");

    let (write_status, write_body) =
        post(&harness, viewer(), Some(&save_body(settings())), &[]).await;
    assert_eq!(write_status, StatusCode::FORBIDDEN);
    assert_eq!(
        write_body["detail"]["error"],
        "Only proxy admins can manage coordination Redis settings"
    );
}

// The admin-view check runs before the settings read, so a team admin never reads the row.
#[tokio::test]
async fn a_caller_without_admin_view_cannot_read_settings() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Err(SettingsFailure::Database("settings were read".to_owned()));
    let harness = Harness::start(parts);
    let (status, body) = get(&harness, principal(Role::TeamAdmin)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["detail"]["error"],
        "Only proxy admins can manage coordination Redis settings"
    );
}

// LiteLLM enforces the proxy admin before its database guard, so a viewer with no database gets 403.
#[tokio::test]
async fn a_viewer_gets_403_before_the_database_guard() {
    let parts = HarnessParts {
        settings: FakeSettings::default(),
        database: None,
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
    let (status, body) = post(&harness, viewer(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["detail"]["error"],
        "Only proxy admins can manage coordination Redis settings"
    );
}

#[tokio::test]
async fn viewers_cannot_test_connections() {
    let harness = Harness::start(HarnessParts::default());
    let (status, body) = test(&harness, viewer(), Some(&save_body(settings()))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["detail"]["error"],
        "Only proxy admins can manage coordination Redis settings"
    );
}

#[tokio::test]
async fn non_admin_roles_cannot_save_settings() {
    let harness = Harness::start(HarnessParts::default());
    let caller = principal(Role::TeamAdmin);
    let (status, body) = post(&harness, caller, Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["detail"]["error"],
        "Only proxy admins can manage coordination Redis settings"
    );
}

#[tokio::test]
async fn an_anonymous_caller_reads_nothing() {
    let harness = Harness::start(HarnessParts::default());
    let (status, _body) = send_anonymous(&harness, Method::GET, SETTINGS_PATH, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_anonymous_caller_saves_nothing() {
    let harness = Harness::start(HarnessParts::default());
    let body = save_body(settings());
    let (status, _answer) =
        send_anonymous(&harness, Method::POST, SETTINGS_PATH, Some(&body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(harness.database.as_ref().unwrap().written().is_empty());
}

#[tokio::test]
async fn an_anonymous_caller_tests_no_connection() {
    let harness = Harness::start(HarnessParts::default());
    let body = save_body(settings());
    let (status, _answer) = send_anonymous(&harness, Method::POST, TEST_PATH, Some(&body)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(harness.probe_builds(), 0);
}

#[tokio::test]
async fn the_admin_view_predicate_lets_a_viewer_read_persisted_settings() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(json!({"host": "redis-a", "password": "secret"})));
    let harness = Harness::start(parts);
    let (status, body) = get(&harness, viewer()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["values"]["host"], "redis-a");
    assert_eq!(body["values"]["password"], super::support::REDACTED);
    assert_eq!(harness.probe_builds(), 0);
}

#[tokio::test]
async fn an_admin_saves_settings() {
    let harness = Harness::start(HarnessParts::default());
    let (status, body) = post(&harness, admin(), Some(&save_body(settings())), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "success");
    assert_eq!(harness.database.as_ref().unwrap().written().len(), 1);
}
