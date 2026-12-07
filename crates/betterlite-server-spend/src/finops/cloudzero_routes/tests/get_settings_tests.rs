#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::finops::cloudzero_settings::CloudZeroSettings;
use betterlite_models::cloudzero_endpoints::CloudZeroSettingsView;
use secrecy::SecretString;

use super::support::{
    FakeCloudZero, admin, call, get_request, internal_user, stored_settings, viewer,
};
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

#[tokio::test]
async fn get_settings_returns_the_masked_configuration() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let view: CloudZeroSettingsView = reply.json();
    assert_eq!(view.api_key_masked.as_deref(), Some("sk-1*********abcd"));
    assert_eq!(view.connection_id.as_deref(), Some("connection-1"));
    assert_eq!(view.timezone.as_deref(), Some("UTC"));
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn get_settings_allows_an_admin_view_caller() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(viewer())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let view: CloudZeroSettingsView = reply.json();
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn get_settings_forbids_an_internal_user() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(internal_user())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail(),
        "Admin-only endpoint. Not allowed to access this."
    );
}

#[tokio::test]
async fn get_settings_reports_a_missing_database_by_its_litellm_message() {
    let state = CloudZeroRoutesState { backend: None };
    let reply = call(&state, get_request("/cloudzero/settings", Some(admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reply.detail().starts_with("DB not connected."));
}

#[tokio::test]
async fn get_settings_marks_an_api_key_only_row_configured() {
    let fake = FakeCloudZero::with_settings(CloudZeroSettings {
        api_key: Some(SecretString::from(String::from("sk-only-api-key"))),
        connection_id: None,
        timezone: None,
    });
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let view: CloudZeroSettingsView = reply.json();
    assert_eq!(view.status.as_deref(), Some("configured"));
    assert_eq!(view.connection_id, None);
    assert_eq!(view.timezone, None);
}

#[tokio::test]
async fn get_settings_marks_a_timezone_only_row_configured() {
    let fake = FakeCloudZero::with_settings(CloudZeroSettings {
        api_key: None,
        connection_id: None,
        timezone: Some(String::from("Europe/Berlin")),
    });
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let view: CloudZeroSettingsView = reply.json();
    assert_eq!(view.status.as_deref(), Some("configured"));
    assert_eq!(view.api_key_masked, None);
    assert_eq!(view.connection_id, None);
}
