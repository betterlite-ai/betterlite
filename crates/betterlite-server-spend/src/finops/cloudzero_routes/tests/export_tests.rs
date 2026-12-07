#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::cloudzero_endpoints::CloudZeroExportResponse;
use chrono::{TimeZone as _, Utc};
use secrecy::ExposeSecret as _;

use super::support::{FakeCloudZero, admin, call, post_request, stored_settings, viewer};
use crate::finops::cloudzero::schedule::ExportOperation;
use crate::finops::cloudzero::schedule::error::CloudZeroExportError;
use crate::finops::cloudzero_routes::backend::CloudZeroRunError;
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

#[tokio::test]
async fn export_uses_the_stored_settings() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let body = r#"{"limit": 5, "operation": "sum", "start_time_utc": "2026-01-01T00:00:00Z", "end_time_utc": "2026-01-02T00:00:00Z"}"#;
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let answer: CloudZeroExportResponse = reply.json();
    assert_eq!(answer.message, "CloudZero export completed successfully");
    assert_eq!(answer.status, "success");
    assert_eq!(answer.records_exported, None);
    assert_eq!(answer.dry_run_data, None);
    assert_eq!(answer.summary, None);
    let calls = fake.export_calls();
    assert_eq!(calls.len(), 1);
    let (settings, request) = &calls[0];
    let stored = settings.as_ref().expect("the stored settings");
    assert_eq!(
        stored.api_key.as_ref().expect("a key").expose_secret(),
        "sk-1234567890abcd"
    );
    assert_eq!(request.limit, Some(5));
    assert_eq!(request.operation, ExportOperation::Sum);
    assert_eq!(
        request.start_time_utc,
        Some(Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap())
    );
    assert_eq!(
        request.end_time_utc,
        Some(Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap())
    );
}

#[tokio::test]
async fn export_defaults_the_operation_to_replace_hourly() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = fake.export_calls();
    let (_, request) = &calls[0];
    assert_eq!(request.limit, None);
    assert_eq!(request.operation, ExportOperation::ReplaceHourly);
    assert_eq!(request.start_time_utc, None);
    assert_eq!(request.end_time_utc, None);
}

#[tokio::test]
async fn export_passes_no_settings_when_none_are_stored() {
    let fake = FakeCloudZero::default();
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = fake.export_calls();
    assert!(calls[0].0.is_none());
}

#[tokio::test]
async fn export_wraps_a_missing_configuration_error() {
    let fake = FakeCloudZero::default().with_export_error(CloudZeroRunError::Export(Box::new(
        CloudZeroExportError::MissingConfiguration,
    )));
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail(),
        "Failed to perform CloudZero export: CloudZero configuration missing. Please set CLOUDZERO_API_KEY and CLOUDZERO_CONNECTION_ID environment variables."
    );
}

#[tokio::test]
async fn export_forbids_an_admin_view_caller() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(viewer()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(fake.export_calls().is_empty());
}

#[tokio::test]
async fn export_wraps_a_missing_database() {
    let state = CloudZeroRoutesState { backend: None };
    let reply = call(
        &state,
        post_request("/cloudzero/export", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        reply
            .detail()
            .starts_with("Failed to perform CloudZero export: DB not connected.")
    );
}
