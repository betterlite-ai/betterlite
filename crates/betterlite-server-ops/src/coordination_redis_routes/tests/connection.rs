use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use secrecy::ExposeSecret as _;
use tokio::time::Instant;

use super::support::{
    Harness, HarnessParts, HarnessSwitch, ProbePlan, REDACTED, admin, events, json, json_object,
    save_body, test,
};
use crate::coordination_redis_routes::settings::SettingsFailure;

fn settings() -> JsonValue {
    json!({"host": "redis-a", "password": "secret-1"})
}

fn healthy_parts() -> HarnessParts {
    let mut parts = HarnessParts::default();
    parts.settings.current = Ok(Some(settings()));
    parts
}

#[tokio::test]
async fn a_healthy_connection_is_a_200_with_a_null_error() {
    let harness = Harness::start(healthy_parts());
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json!({"host": "redis-a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "healthy");
    assert_eq!(body["error"], JsonValue::Null);
    assert_eq!(harness.probe_builds(), 1);
    assert_eq!(harness.probe_disconnects(), 1);
}

#[tokio::test]
async fn the_connection_test_needs_no_database_and_no_storage_enabled() {
    let mut parts = healthy_parts();
    parts.database = None;
    parts.store_model_in_db = HarnessSwitch(false);
    let harness = Harness::start(parts);
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json!({"host": "redis-a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "healthy");
}

#[tokio::test]
async fn a_failed_ping_is_an_unhealthy_200_with_the_credential_scrubbed() {
    let mut parts = healthy_parts();
    parts.probe = ProbePlan::PingError("auth failed for secret-1".to_owned());
    let harness = Harness::start(parts);
    // The route scrubs the merged settings, so the marker restores the saved password first.
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json_object([
            ("host", JsonValue::from("redis-a")),
            ("password", JsonValue::from(REDACTED)),
        ]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "unhealthy");
    assert_eq!(
        body["error"],
        JsonValue::String(format!("auth failed for {REDACTED}"))
    );
    assert!(!body.to_string().contains("secret-1"));
    assert_eq!(harness.probe_disconnects(), 1);
}

#[tokio::test]
async fn a_client_build_failure_is_an_unhealthy_200_and_disconnects_nothing() {
    let mut parts = healthy_parts();
    parts.probe = ProbePlan::BuildError("cannot connect with secret-1".to_owned());
    let harness = Harness::start(parts);
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json_object([
            ("host", JsonValue::from("redis-a")),
            ("password", JsonValue::from(REDACTED)),
        ]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "unhealthy");
    assert_eq!(
        body["error"],
        JsonValue::String(format!("cannot connect with {REDACTED}"))
    );
    assert_eq!(harness.probe_builds(), 1);
    assert_eq!(harness.probe_disconnects(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_slow_ping_times_out_after_five_seconds_and_still_disconnects() {
    let mut parts = healthy_parts();
    parts.probe = ProbePlan::Slow;
    let harness = Harness::start(parts);
    let started = Instant::now();
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json!({"host": "redis-a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "unhealthy");
    assert_eq!(body["error"], "Connection timed out after 5.0s");
    assert_eq!(started.elapsed(), Duration::from_secs(5));
    assert_eq!(harness.probe_disconnects(), 1);
}

#[tokio::test]
async fn a_connection_test_without_a_target_is_a_400_and_builds_nothing() {
    let mut parts = HarnessParts::default();
    parts.settings.validation = super::support::ValidationPlan::MissingTarget;
    let harness = Harness::start(parts);
    let (status, body) = test(&harness, admin(), Some(&save_body(json!({})))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"]["error"],
        "coordination_redis needs a connection target: set one of host, url, startup_nodes, or sentinel_nodes"
    );
    assert_eq!(harness.probe_builds(), 0);
}

#[tokio::test]
async fn a_connection_test_resolves_a_redacted_password_from_the_saved_block() {
    let harness = Harness::start(healthy_parts());
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json_object([(
            "password",
            JsonValue::from(REDACTED),
        )]))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "healthy");
    let built = harness.built_params();
    assert_eq!(built.len(), 1);
    let password = built[0].password.as_ref().unwrap().expose_secret();
    assert_eq!(password, "secret-1");
}

#[tokio::test]
async fn a_connection_test_never_writes_the_config_row() {
    let harness = Harness::start(healthy_parts());
    let (status, _body) = test(
        &harness,
        admin(),
        Some(&save_body(json!({"host": "redis-a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(harness.database.as_ref().unwrap().written().is_empty());
    assert!(events(&harness.timeline).is_empty());
    assert!(harness.audit.taken().is_empty());
}

#[tokio::test]
async fn a_failed_saved_settings_read_is_a_500_for_the_connection_test() {
    let mut parts = HarnessParts::default();
    parts.settings.current = Err(SettingsFailure::Database("the read failed".to_owned()));
    let harness = Harness::start(parts);
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json!({"host": "redis-a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"],
        "Error reading coordination Redis settings: the read failed"
    );
    assert_eq!(harness.probe_builds(), 0);
}

#[tokio::test]
async fn a_connection_test_with_an_invalid_field_is_a_400() {
    let mut parts = HarnessParts::default();
    parts.settings.validation =
        super::support::ValidationPlan::InvalidFields("['port']".to_owned());
    let harness = Harness::start(parts);
    let (status, body) = test(
        &harness,
        admin(),
        Some(&save_body(json!({"host": "redis-a"}))),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"]["error"],
        "Invalid coordination_redis settings for fields: ['port']"
    );
    assert_eq!(harness.probe_builds(), 0);
}
