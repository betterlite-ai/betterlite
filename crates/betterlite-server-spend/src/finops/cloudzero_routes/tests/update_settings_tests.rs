#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::finops::cloudzero_settings::CloudZeroSettings;
use betterlite_models::cloudzero_endpoints::CloudZeroInitResponse;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{
    FakeCloudZero, admin, call, internal_user, put_request, stored_settings, viewer,
};

#[tokio::test]
async fn update_settings_merges_the_provided_field() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"connection_id": "connection-2"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let answer: CloudZeroInitResponse = reply.json();
    assert_eq!(answer.message, "CloudZero settings updated successfully");
    assert_eq!(answer.status, "success");
    let written = fake.written().expect("a write");
    assert_eq!(written.api_key.expose_secret(), "sk-1234567890abcd");
    assert_eq!(written.connection_id, "connection-2");
    assert_eq!(written.timezone, "UTC");
}

#[tokio::test]
async fn update_settings_accepts_an_api_key_alone() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"api_key": "sk-api-key-only"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let written = fake.written().expect("a write");
    assert_eq!(written.api_key.expose_secret(), "sk-api-key-only");
    assert_eq!(written.connection_id, "connection-1");
    assert_eq!(written.timezone, "UTC");
}

#[tokio::test]
async fn update_settings_replaces_every_provided_field() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let body = r#"{"api_key": "sk-new-key-value", "connection_id": "connection-9", "timezone": "Europe/Paris"}"#;
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let written = fake.written().expect("a write");
    assert_eq!(written.api_key.expose_secret(), "sk-new-key-value");
    assert_eq!(written.connection_id, "connection-9");
    assert_eq!(written.timezone, "Europe/Paris");
}

#[tokio::test]
async fn update_settings_keeps_a_provided_empty_string() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let body = r#"{"api_key": "", "timezone": "Europe/Paris"}"#;
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let written = fake.written().expect("a write");
    assert_eq!(written.api_key.expose_secret(), "");
    assert_eq!(written.timezone, "Europe/Paris");
}

#[tokio::test]
async fn update_settings_writes_every_field_before_initialization() {
    let fake = FakeCloudZero::default();
    let body = r#"{"api_key": "sk-first-key", "connection_id": "connection-1", "timezone": "UTC"}"#;
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let written = fake.written().expect("a write");
    assert_eq!(written.api_key.expose_secret(), "sk-first-key");
    assert_eq!(written.connection_id, "connection-1");
    assert_eq!(written.timezone, "UTC");
}

#[tokio::test]
async fn update_settings_reports_a_stored_row_missing_a_field() {
    let stored = CloudZeroSettings {
        api_key: Some(SecretString::from("sk-1234567890abcd")),
        connection_id: None,
        timezone: None,
    };
    let fake = FakeCloudZero::with_settings(stored);
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"timezone": "Europe/Paris"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn update_settings_requires_initialized_settings() {
    let fake = FakeCloudZero::default();
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"connection_id": "connection-2"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail(),
        "CloudZero settings not found. Please initialize settings first using /cloudzero/init"
    );
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn update_settings_forbids_an_admin_view_caller() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(viewer()),
            r#"{"connection_id": "connection-2"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn update_settings_forbids_an_internal_user() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(internal_user()),
            r#"{"connection_id": "connection-2"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}
