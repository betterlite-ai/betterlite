#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::cloudzero_endpoints::CloudZeroSettingsView;

use super::support::{FakeCloudZero, admin, call, get_request, viewer};

#[tokio::test]
async fn missing_settings_returns_null_fields_for_an_admin() {
    let fake = FakeCloudZero::default();
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let view: CloudZeroSettingsView = reply.json();
    assert_eq!(view.api_key_masked, None);
    assert_eq!(view.connection_id, None);
    assert_eq!(view.timezone, None);
    assert_eq!(view.status, None);
}

#[tokio::test]
async fn missing_settings_returns_null_fields_for_an_admin_view() {
    let fake = FakeCloudZero::default();
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(viewer())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let view: CloudZeroSettingsView = reply.json();
    assert_eq!(view.status, None);
}
