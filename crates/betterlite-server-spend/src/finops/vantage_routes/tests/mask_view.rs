#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::vantage_endpoints::VantageSettingsView;

use super::support::FakeStore;
use super::support::admin;
use super::support::app;
use super::support::call;
use super::support::get_request;
use super::support::loggers_with;
use super::support::settings;
use super::support::with_caller;
use crate::finops::vantage::store::VantageCallbackList;

async fn view_for(api_key: Option<&str>, token: Option<&str>) -> VantageSettingsView {
    let store = FakeStore::with_settings(settings(api_key, token, Some("https://api.vantage.sh")));
    let app = app(Some(store), loggers_with(VantageCallbackList::Success));
    let reply = call(app, with_caller(get_request(), Some(&admin()))).await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.json()
}

#[tokio::test]
async fn mask_hides_every_character_of_a_short_credential() {
    let view = view_for(Some("12345678"), Some("abcdefgh")).await;
    assert_eq!(view.api_key_masked.as_deref(), Some("********"));
    assert_eq!(view.integration_token_masked.as_deref(), Some("********"));
}

#[tokio::test]
async fn mask_keeps_the_first_and_last_four_characters() {
    let view = view_for(Some("123456789"), Some("abcdefghijkl")).await;
    assert_eq!(view.api_key_masked.as_deref(), Some("1234*6789"));
    assert_eq!(
        view.integration_token_masked.as_deref(),
        Some("abcd****ghij")
    );
}

#[tokio::test]
async fn mask_leaves_an_empty_credential_empty() {
    let view = view_for(Some(""), Some("")).await;
    assert_eq!(view.api_key_masked.as_deref(), Some(""));
    assert_eq!(view.integration_token_masked.as_deref(), Some(""));
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn mask_keeps_missing_credentials_absent() {
    let view = view_for(None, Some("token-123456789")).await;
    assert!(view.api_key_masked.is_none());
    assert_eq!(
        view.integration_token_masked.as_deref(),
        Some("toke*******6789")
    );
    assert_eq!(view.status.as_deref(), Some("configured"));
}
