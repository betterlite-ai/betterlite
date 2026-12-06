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
use super::support::lock;
use super::support::loggers_with;
use super::support::settings;
use super::support::update_request;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

#[tokio::test]
async fn update_settings_changes_only_the_given_field() {
    let store = FakeStore::with_settings(settings(
        Some("old-key-123456"),
        Some("old-token-123456"),
        Some("https://api.vantage.sh"),
    ));
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"api_key":"new-key-123456"}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let response: VantageInitResponse = reply.json();
    assert_eq!(response.message, "Vantage settings updated successfully");
    assert_eq!(response.status, "success");
    let saved = store.saved().expect("a saved row");
    assert_eq!(saved.api_key.expose_secret(), "new-key-123456");
    assert_eq!(saved.integration_token.expose_secret(), "old-token-123456");
    assert_eq!(saved.base_url, "https://api.vantage.sh");
}

#[tokio::test]
async fn update_settings_replaces_the_base_url() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ));
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"base_url":"https://eu.vantage.sh"}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let saved = store.saved().expect("a saved row");
    assert_eq!(saved.base_url, "https://eu.vantage.sh");
    assert_eq!(saved.api_key.expose_secret(), "key-123456789");
    assert_eq!(saved.integration_token.expose_secret(), "token-123456789");
}

#[tokio::test]
async fn update_settings_before_init_returns_404() {
    let store = FakeStore::empty();
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"base_url":"https://eu.vantage.sh"}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail_error(),
        "Vantage settings not found. Please initialize settings first using /vantage/init"
    );
    assert!(store.saved().is_none());
}

#[tokio::test]
async fn update_settings_accepts_an_explicit_empty_base_url() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ));
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"base_url":""}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let saved = store.saved().expect("a saved row");
    assert_eq!(saved.base_url, "");
}

#[tokio::test]
async fn update_settings_fills_a_missing_credential_with_an_empty_one() {
    let store = FakeStore::with_settings(settings(
        None,
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ));
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let body = r#"{"base_url":"https://eu.vantage.sh"}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    let saved = store.saved().expect("a saved row");
    assert_eq!(saved.api_key.expose_secret(), "");
    assert_eq!(saved.integration_token.expose_secret(), "token-123456789");
}

#[tokio::test]
async fn update_settings_reports_database_unavailable() {
    let app = app(None, loggers_with(VantageCallbackList::Success));
    let body = r#"{"base_url":"https://eu.vantage.sh"}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}

#[tokio::test]
async fn update_settings_reports_a_save_failure() {
    let store = FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ));
    *lock(&store.save_failure) = Some(SettingsRowError::Shape {
        param: "vantage_settings",
    });
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let body = r#"{"base_url":"https://eu.vantage.sh"}"#;
    let reply = call(app, with_caller(update_request(body), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        "Failed to update Vantage settings: the vantage_settings config row does not hold a mapping"
    );
}
