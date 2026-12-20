#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::vantage_endpoints::VantageInitResponse;
use secrecy::ExposeSecret as _;

use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::init_request;
use super::support::lock;
use super::support::loggers_with;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

#[tokio::test]
async fn init_settings_stores_both_credentials() {
    let store = FakeStore::empty();
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"api_key":"key-123456789","integration_token":"token-123456789"}"#;
    let reply = call(app, with_caller(init_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let response: VantageInitResponse = reply.json();
    assert_eq!(
        response.message,
        "Vantage settings initialized successfully"
    );
    assert_eq!(response.status, "success");
    let saved = store.saved().expect("a saved row");
    assert_eq!(saved.api_key.expose_secret(), "key-123456789");
    assert_eq!(saved.integration_token.expose_secret(), "token-123456789");
    assert_eq!(saved.base_url, "https://api.vantage.sh");
    let stored = store.stored().expect("a stored row");
    assert_eq!(stored.base_url.as_deref(), Some("https://api.vantage.sh"));
}

#[tokio::test]
async fn init_settings_keeps_the_given_base_url() {
    let store = FakeStore::empty();
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"api_key":"key-123456789","integration_token":"token-123456789","base_url":"https://eu.vantage.sh"}"#;
    let reply = call(app, with_caller(init_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let saved = store.saved().expect("a saved row");
    assert_eq!(saved.base_url, "https://eu.vantage.sh");
}

#[tokio::test]
async fn init_settings_reports_a_save_failure() {
    let store = FakeStore::empty();
    *lock(&store.save_failure) = Some(SettingsRowError::Shape {
        param: "vantage_settings",
    });
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let body = r#"{"api_key":"key-123456789","integration_token":"token-123456789"}"#;
    let reply = call(app, with_caller(init_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        "Failed to initialize Vantage settings: the vantage_settings config row does not hold a mapping"
    );
}

#[tokio::test]
async fn init_settings_requires_a_database() {
    let app = app(None, loggers_with(VantageCallbackList::Success));
    let body = r#"{"api_key":"key-123456789","integration_token":"token-123456789"}"#;
    let reply = call(app, with_caller(init_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}
