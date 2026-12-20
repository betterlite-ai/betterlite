#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;

use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::loggers_with;
use super::support::settings;
use super::support::update_request;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

const NO_FIELDS: &str = "At least one field must be provided for update";

#[tokio::test]
async fn update_no_fields_returns_400() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        None,
    ));
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(update_request("{}"), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail_error(), NO_FIELDS);
    assert!(store.saved().is_none());
}

#[tokio::test]
async fn update_no_fields_precedes_the_missing_settings_check() {
    let store = FakeStore::empty();
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(update_request("{}"), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail_error(), NO_FIELDS);
    assert_eq!(store.delete_count(), 0);
}

#[tokio::test]
async fn update_explicit_nulls_count_as_no_fields() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        None,
    ));
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"api_key":null,"integration_token":null,"base_url":null}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.detail_error(), NO_FIELDS);
    assert!(store.saved().is_none());
}
