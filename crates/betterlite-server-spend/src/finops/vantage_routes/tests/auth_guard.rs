#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use serde::Deserialize;

use super::support::FakeStore;
use super::support::admin_viewer;
use super::support::app;
use super::support::call;
use super::support::delete_request;
use super::support::get_request;
use super::support::init_request;
use super::support::loggers_with;
use super::support::settings;
use super::support::update_request;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

const VALID_INIT: &str = r#"{"api_key":"key-123456789","integration_token":"token-123456789"}"#;
const VALID_UPDATE: &str = r#"{"base_url":"https://eu.vantage.sh"}"#;

fn configured_store() -> Arc<FakeStore> {
    FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ))
}

#[derive(Deserialize)]
struct ErrorBody {
    error: ErrorFields,
}

#[derive(Deserialize)]
struct ErrorFields {
    message: String,
}

fn unauthorized_message(reply: &super::support::Reply) -> String {
    reply.json::<ErrorBody>().error.message
}

#[tokio::test]
async fn auth_get_without_caller_is_401() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, get_request()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(unauthorized_message(&reply), "the API key is not valid");
}

#[tokio::test]
async fn auth_update_without_caller_is_401() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, update_request(VALID_UPDATE)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_init_without_caller_is_401() {
    let app = app(
        Some(FakeStore::empty()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, init_request(VALID_INIT)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_delete_without_caller_is_401() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, delete_request()).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_precedes_body_validation() {
    let app = app(
        Some(configured_store()),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(app, update_request("{")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_update_rejects_admin_view_role() {
    let store = configured_store();
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(update_request(VALID_UPDATE), Some(&admin_viewer())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::NotAllowedAccess.as_str()
    );
    assert!(store.saved().is_none());
}

#[tokio::test]
async fn auth_init_rejects_admin_view_role() {
    let store = FakeStore::empty();
    let app = app(
        Some(Arc::clone(&store)),
        loggers_with(VantageCallbackList::Success),
    );
    let reply = call(
        app,
        with_caller(init_request(VALID_INIT), Some(&admin_viewer())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::NotAllowedAccess.as_str()
    );
    assert!(store.saved().is_none());
}

#[tokio::test]
async fn auth_delete_rejects_admin_view_role() {
    let store = configured_store();
    let loggers = loggers_with(VantageCallbackList::Callbacks);
    let app = app(Some(Arc::clone(&store)), Arc::clone(&loggers));
    let reply = call(app, with_caller(delete_request(), Some(&admin_viewer()))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.detail_error(),
        CommonProxyErrors::NotAllowedAccess.as_str()
    );
    assert_eq!(store.delete_count(), 0);
    assert!(loggers.has_registered_in(VantageCallbackList::Callbacks));
}
