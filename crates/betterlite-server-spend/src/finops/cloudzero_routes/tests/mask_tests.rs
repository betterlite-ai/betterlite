#![cfg(test)]

use axum::http::StatusCode;
use betterlite_db::finops::cloudzero_settings::CloudZeroSettings;
use betterlite_models::cloudzero_endpoints::CloudZeroSettingsView;
use secrecy::SecretString;

use super::support::{FakeCloudZero, admin, call, get_request};

fn stored_key(key: &str) -> CloudZeroSettings {
    CloudZeroSettings {
        api_key: Some(SecretString::from(key.to_owned())),
        connection_id: Some(String::from("connection-1")),
        timezone: Some(String::from("UTC")),
    }
}

async fn masked(key: &str) -> CloudZeroSettingsView {
    let fake = FakeCloudZero::with_settings(stored_key(key));
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    reply.json()
}

#[tokio::test]
async fn mask_shows_the_first_and_last_four_characters() {
    let view = masked("abcdefghijkl").await;
    assert_eq!(view.api_key_masked.as_deref(), Some("abcd****ijkl"));
}

#[tokio::test]
async fn mask_hides_a_short_key_entirely() {
    let view = masked("short").await;
    assert_eq!(view.api_key_masked.as_deref(), Some("*****"));
}

#[tokio::test]
async fn mask_hides_a_key_of_exactly_eight_characters() {
    let view = masked("12345678").await;
    assert_eq!(view.api_key_masked.as_deref(), Some("********"));
}

#[tokio::test]
async fn mask_leaves_an_empty_key_empty() {
    let view = masked("").await;
    assert_eq!(view.api_key_masked.as_deref(), Some(""));
    assert_eq!(view.status.as_deref(), Some("configured"));
}

#[tokio::test]
async fn mask_does_not_touch_the_connection_id_or_timezone() {
    let view = masked("sk-1234567890abcd").await;
    assert_eq!(view.connection_id.as_deref(), Some("connection-1"));
    assert_eq!(view.timezone.as_deref(), Some("UTC"));
}
