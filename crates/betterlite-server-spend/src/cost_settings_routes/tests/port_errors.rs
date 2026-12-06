use std::sync::Arc;

use axum::http::Method;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;

use super::support::send;
use crate::cost_settings_routes::port::ConfigOverlayPortError;
use crate::cost_settings_routes::port::ConfigSnapshot;
use crate::cost_settings_routes::testing::FakeOverlayPort;

const DISCOUNT_PATH: &str = "/config/cost_discount_config";
const MARGIN_PATH: &str = "/config/cost_margin_config";
const SWITCH_PATH: &str = "/config/block_requests_for_models_without_pricing";

async fn get_with_error(path: &str, error: ConfigOverlayPortError) -> (StatusCode, JsonValue) {
    let mut fake = FakeOverlayPort::new(ConfigSnapshot::default());
    fake.reload_error = Some(error);
    let port = Arc::new(fake);
    send(&port, Method::GET, path, None, true).await
}

async fn patch_with_error(
    path: &str,
    payload: JsonValue,
    error: ConfigOverlayPortError,
) -> (StatusCode, JsonValue, Arc<FakeOverlayPort>) {
    let mut fake = FakeOverlayPort::new(ConfigSnapshot::default());
    fake.reload_error = Some(error);
    let port = Arc::new(fake);
    let (status, body) = send(&port, Method::PATCH, path, Some(payload), true).await;
    (status, body, port)
}

#[tokio::test]
async fn port_error_discount_get_database_unavailable() {
    let (status, body) =
        get_with_error(DISCOUNT_PATH, ConfigOverlayPortError::DatabaseUnavailable).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"values": {}}));
}

#[tokio::test]
async fn port_error_discount_get_reload() {
    let (status, body) = get_with_error(DISCOUNT_PATH, ConfigOverlayPortError::Reload).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"values": {}}));
}

#[tokio::test]
async fn port_error_margin_get_database_unavailable() {
    let (status, body) =
        get_with_error(MARGIN_PATH, ConfigOverlayPortError::DatabaseUnavailable).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"values": {}}));
}

#[tokio::test]
async fn port_error_margin_get_reload() {
    let (status, body) = get_with_error(MARGIN_PATH, ConfigOverlayPortError::Reload).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"values": {}}));
}

#[tokio::test]
async fn port_error_discount_patch_database_unavailable() {
    let (status, body, port) = patch_with_error(
        DISCOUNT_PATH,
        serde_json::json!({"openai": 0.5}),
        ConfigOverlayPortError::DatabaseUnavailable,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update cost discount config: the config database is not reachable"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn port_error_discount_patch_reload() {
    let (status, body, port) = patch_with_error(
        DISCOUNT_PATH,
        serde_json::json!({"openai": 0.5}),
        ConfigOverlayPortError::Reload,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update cost discount config: the config could not be reloaded"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn port_error_margin_patch_database_unavailable() {
    let (status, body, port) = patch_with_error(
        MARGIN_PATH,
        serde_json::json!({"openai": 0.5}),
        ConfigOverlayPortError::DatabaseUnavailable,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update cost margin config: the config database is not reachable"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn port_error_margin_patch_reload() {
    let (status, body, port) = patch_with_error(
        MARGIN_PATH,
        serde_json::json!({"openai": 0.5}),
        ConfigOverlayPortError::Reload,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update cost margin config: the config could not be reloaded"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn port_error_switch_patch_database_unavailable() {
    let (status, body, port) = patch_with_error(
        SWITCH_PATH,
        serde_json::json!({"enabled": true}),
        ConfigOverlayPortError::DatabaseUnavailable,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update setting: the config database is not reachable"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn port_error_switch_patch_reload() {
    let (status, body, port) = patch_with_error(
        SWITCH_PATH,
        serde_json::json!({"enabled": true}),
        ConfigOverlayPortError::Reload,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update setting: the config could not be reloaded"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}
