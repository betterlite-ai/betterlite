#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::vantage_endpoints::VantageInitResponse;

use super::support::FakeLogger;
use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::delete_error;
use super::support::delete_request;
use super::support::lock;
use super::support::settings;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;
use crate::finops::vantage::store::VantageLoggers;

fn registered_loggers() -> Arc<VantageLoggers> {
    let loggers = VantageLoggers::new();
    loggers.register(Arc::new(FakeLogger), VantageCallbackList::Callbacks);
    loggers.register(Arc::new(FakeLogger), VantageCallbackList::Success);
    Arc::new(loggers)
}

#[tokio::test]
async fn delete_settings_removes_the_row_and_general_callbacks() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ));
    let loggers = registered_loggers();
    let app = app(Some(Arc::clone(&store)), Arc::clone(&loggers));
    let reply = call(app, with_caller(delete_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let response: VantageInitResponse = reply.json();
    assert_eq!(response.message, "Vantage settings deleted successfully");
    assert_eq!(response.status, "success");
    assert!(store.stored().is_none());
    assert_eq!(store.delete_count(), 1);
    assert!(!loggers.has_registered_in(VantageCallbackList::Callbacks));
    assert!(loggers.has_registered_in(VantageCallbackList::Success));
}

#[tokio::test]
async fn delete_settings_returns_404_when_absent_and_keeps_callbacks() {
    let store = FakeStore::empty();
    let loggers = registered_loggers();
    let app = app(Some(Arc::clone(&store)), Arc::clone(&loggers));
    let reply = call(app, with_caller(delete_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail_error(), "Vantage settings not found");
    assert_eq!(store.delete_count(), 1);
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
}

#[tokio::test]
async fn delete_settings_reports_database_unavailable() {
    let loggers = registered_loggers();
    let app = app(None, Arc::clone(&loggers));
    let reply = call(app, with_caller(delete_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
}

#[tokio::test]
async fn delete_settings_reports_a_delete_failure_and_keeps_callbacks() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        None,
    ));
    *lock(&store.delete_failure) = Some(delete_error());
    let loggers = registered_loggers();
    let app = app(Some(store), Arc::clone(&loggers));
    let reply = call(app, with_caller(delete_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        "Failed to delete Vantage settings: statement returned no row"
    );
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
}
