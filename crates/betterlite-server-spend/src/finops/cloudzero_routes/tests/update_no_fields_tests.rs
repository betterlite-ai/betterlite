#![cfg(test)]

use axum::http::StatusCode;

use super::support::{FakeCloudZero, admin, call, internal_user, put_request, stored_settings};
use crate::finops::cloudzero_routes::state::CloudZeroRoutesState;

const NO_FIELDS: &str = "At least one field must be provided for update";

#[tokio::test]
async fn update_no_fields_rejects_an_empty_object() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), NO_FIELDS);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn update_no_fields_is_checked_before_the_database() {
    let state = CloudZeroRoutesState { backend: None };
    let reply = call(
        &state,
        put_request("/cloudzero/settings", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), NO_FIELDS);
}

#[tokio::test]
async fn update_no_fields_treats_empty_strings_as_absent() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let body = r#"{"api_key": "", "connection_id": "", "timezone": ""}"#;
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(admin()), body),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail(), NO_FIELDS);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn update_no_fields_still_requires_the_proxy_admin_role() {
    let fake = FakeCloudZero::with_settings(stored_settings());
    let reply = call(
        &fake.state(),
        put_request("/cloudzero/settings", Some(internal_user()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}
