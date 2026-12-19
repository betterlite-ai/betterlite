#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::cloudzero_endpoints::CloudZeroInitResponse;

use super::support::{
    FakeCloudZero, admin, call, delete_request, internal_user, stored_settings, viewer,
};
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

#[tokio::test]
async fn delete_settings_removes_the_configured_row() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        delete_request("/cloudzero/delete", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let answer: CloudZeroInitResponse = reply.json();
    assert_eq!(answer.message, "CloudZero settings deleted successfully");
    assert_eq!(answer.status, "success");
    assert!(fake.deleted());
}

#[tokio::test]
async fn delete_settings_reports_absent_settings() {
    let fake = FakeCloudZero::default();
    let reply = call(
        &fake.state(),
        delete_request("/cloudzero/delete", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail(), "CloudZero settings not found");
    assert!(!fake.deleted());
}

#[tokio::test]
async fn delete_settings_forbids_an_admin_view_caller() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        delete_request("/cloudzero/delete", Some(viewer())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert!(!fake.deleted());
}

#[tokio::test]
async fn delete_settings_forbids_an_internal_user() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        delete_request("/cloudzero/delete", Some(internal_user())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn delete_settings_reports_a_missing_database() {
    let state = CloudZeroRoutesState { backend: None };
    let reply = call(&state, delete_request("/cloudzero/delete", Some(admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(reply.detail().starts_with("DB not connected."));
}
