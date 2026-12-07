#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;

use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::decrypt_api_key_error;
use super::support::decrypt_token_error;
use super::support::get_request;
use super::support::lock;
use super::support::loggers_with;
use super::support::settings;
use super::support::update_request;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

const API_KEY_MESSAGE: &str =
    "Failed to decrypt Vantage API key. Check your salt key configuration.";
const TOKEN_MESSAGE: &str =
    "Failed to decrypt Vantage integration token. Check your salt key configuration.";

fn configured_store() -> Arc<FakeStore> {
    FakeStore::with_settings(settings(
        Some("key-123456789"),
        Some("token-123456789"),
        Some("https://api.vantage.sh"),
    ))
}

#[tokio::test]
async fn decrypt_get_reports_the_api_key_failure() {
    let store = configured_store();
    *lock(&store.load_failure) = Some(decrypt_api_key_error());
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail_error(), API_KEY_MESSAGE);
}

#[tokio::test]
async fn decrypt_get_reports_the_integration_token_failure() {
    let store = configured_store();
    *lock(&store.load_failure) = Some(decrypt_token_error());
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail_error(), TOKEN_MESSAGE);
}

#[tokio::test]
async fn decrypt_update_reports_the_api_key_failure() {
    let store = configured_store();
    *lock(&store.load_failure) = Some(decrypt_api_key_error());
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(
        app,
        with_caller(
            update_request(r#"{"base_url":"https://eu.vantage.sh"}"#),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail_error(), API_KEY_MESSAGE);
}

#[tokio::test]
async fn decrypt_update_reports_the_integration_token_failure() {
    let store = configured_store();
    *lock(&store.load_failure) = Some(decrypt_token_error());
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(
        app,
        with_caller(
            update_request(r#"{"base_url":"https://eu.vantage.sh"}"#),
            Some(&admin()),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail_error(), TOKEN_MESSAGE);
}
