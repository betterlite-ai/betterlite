#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::cloudzero_endpoints::CloudZeroInitResponse;
use secrecy::ExposeSecret as _;

use super::support::{FakeCloudZero, admin, call, internal_user, post_request, viewer};
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

#[tokio::test]
async fn init_settings_stores_every_field() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": "sk-init-key", "connection_id": "connection-3", "timezone": "Europe/Paris"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let answer: CloudZeroInitResponse = reply.json();
    assert_eq!(
        answer.message,
        "CloudZero settings initialized successfully"
    );
    assert_eq!(answer.status, "success");
    let written = fake.written().expect("a write");
    assert_eq!(written.api_key.expose_secret(), "sk-init-key");
    assert_eq!(written.connection_id, "connection-3");
    assert_eq!(written.timezone, "Europe/Paris");
}

#[tokio::test]
async fn init_settings_defaults_the_timezone_to_utc() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": "sk-init-key", "connection_id": "connection-3"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let written = fake.written().expect("a write");
    assert_eq!(written.timezone, "UTC");
}

#[tokio::test]
async fn init_settings_forbids_an_admin_view_caller() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": "sk-init-key", "connection_id": "connection-3"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(viewer()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn init_settings_forbids_an_internal_user() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": "sk-init-key", "connection_id": "connection-3"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/init", Some(internal_user()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn init_settings_wraps_a_missing_database() {
    let state = CloudZeroRoutesState { backend: None };
    let body = r#"{"api_key": "sk-init-key", "connection_id": "connection-3"}"#;
    let reply = call(&state, post_request("/cloudzero/init", Some(admin()), body)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply
            .detail()
            .starts_with("Failed to initialize CloudZero settings: DB not connected.")
    );
}
