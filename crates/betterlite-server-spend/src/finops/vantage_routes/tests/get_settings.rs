#![cfg(test)]

use std::sync::Arc;

use betterlite_db::finops::settings_row::SettingsRowError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::vantage_endpoints::VantageSettingsView;

use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::get_request;
use super::support::loggers_with;
use super::support::plain_user;
use super::support::settings;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

#[tokio::test]
async fn get_settings_masks_both_credentials() {
    let store = FakeStore::with_settings(settings(
        Some("123456789"),
        Some("abcdefghij"),
        Some("https://api.vantage.sh"),
    ));
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let view: VantageSettingsView = reply.json();
    assert_eq!(view.api_key_masked.as_deref(), Some("1234*6789"));
    assert_eq!(view.integration_token_masked.as_deref(), Some("abcd**ghij"));
    assert_eq!(view.base_url.as_deref(), Some("https://api.vantage.sh"));
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn get_settings_returns_null_view_when_unconfigured() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let view: VantageSettingsView = reply.json();
    assert!(view.api_key_masked.is_none());
    assert!(view.integration_token_masked.is_none());
    assert!(view.base_url.is_none());
    assert!(view.status.is_none());
}

#[tokio::test]
async fn get_settings_treats_all_null_settings_as_unconfigured() {
    let store = FakeStore::with_settings(settings(None, None, None));
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let view: VantageSettingsView = reply.json();
    assert!(view.status.is_none());
}

#[tokio::test]
async fn get_settings_reports_a_base_url_only_row_as_configured() {
    let store = FakeStore::with_settings(settings(None, None, Some("https://api.vantage.sh")));
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let view: VantageSettingsView = reply.json();
    assert!(view.api_key_masked.is_none());
    assert!(view.integration_token_masked.is_none());
    assert_eq!(view.base_url.as_deref(), Some("https://api.vantage.sh"));
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn get_settings_treats_a_credential_only_row_as_configured() {
    let store = FakeStore::with_settings(settings(Some("123456789"), Some("abcdefghij"), None));
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let view: VantageSettingsView = reply.json();
    assert_eq!(view.api_key_masked.as_deref(), Some("1234*6789"));
    assert_eq!(view.integration_token_masked.as_deref(), Some("abcd**ghij"));
    assert!(view.base_url.is_none());
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn get_settings_treats_a_single_credential_row_as_configured() {
    let store = FakeStore::with_settings(settings(Some("123456789"), None, None));
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::OK);
    let view: VantageSettingsView = reply.json();
    assert_eq!(view.api_key_masked.as_deref(), Some("1234*6789"));
    assert!(view.integration_token_masked.is_none());
    assert!(view.base_url.is_none());
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn get_settings_rejects_plain_user() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(get_request(), Some(&plain_user()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::NotAllowedAccess.as_str()
    );
}

#[tokio::test]
async fn get_settings_does_not_read_the_database_for_a_plain_user() {
    let store = FakeStore::empty();
    *super::support::lock(&store.load_failure) = Some(super::support::decrypt_api_key_error());
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, with_caller(get_request(), Some(&plain_user()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn get_settings_reports_a_read_failure() {
    let store = FakeStore::empty();
    *super::support::lock(&store.load_failure) = Some(SettingsRowError::Shape {
        param: "vantage_settings",
    });
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        "Failed to retrieve Vantage settings: the vantage_settings config row does not hold a mapping"
    );
}

#[tokio::test]
async fn get_settings_reports_database_unavailable() {
    let app = app(None, loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::DbNotConnectedError.as_str()
    );
}
