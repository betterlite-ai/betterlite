use std::sync::Arc;

use axum::http::Method;
use axum::http::StatusCode;

use super::support::litellm_settings;
use super::support::send;
use super::support::send_bytes;
use super::support::snapshot;
use crate::cost_settings_routes::port::ConfigOverlayPortError;
use crate::cost_settings_routes::port::ConfigSnapshot;
use crate::cost_settings_routes::testing::FakeOverlayPort;

const DISCOUNT_PATH: &str = "/config/cost_discount_config";
const MARGIN_PATH: &str = "/config/cost_margin_config";
const SWITCH_PATH: &str = "/config/block_requests_for_models_without_pricing";
const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";

#[tokio::test]
async fn discount_get_returns_the_persisted_map() {
    let port = Arc::new(FakeOverlayPort::new(litellm_settings(serde_json::json!({
        "cost_discount_config": {"openai": 0.5}
    }))));
    let (status, body) = send(&port, Method::GET, DISCOUNT_PATH, None, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"values": {"openai": 0.5}}));
}

#[tokio::test]
async fn adjustment_get_without_a_database_is_a_500() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()).without_database());
    let (status, body) = send(&port, Method::GET, MARGIN_PATH, None, true).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
}

#[tokio::test]
async fn adjustment_get_ignores_a_body_larger_than_the_request_limit() {
    let port = Arc::new(FakeOverlayPort::new(litellm_settings(serde_json::json!({
        "cost_discount_config": {"openai": 0.5}
    }))));
    let oversized = vec![b'{'; 2 * 1024 * 1024 + 1];
    let (status, body) = send_bytes(
        &port,
        Method::GET,
        DISCOUNT_PATH,
        &oversized,
        Some("application/json"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a GET route reads no body, so the body limit never applies, as LiteLLM ignores it"
    );
    assert_eq!(body, serde_json::json!({"values": {"openai": 0.5}}));
}

#[tokio::test]
async fn switch_get_reads_runtime_without_a_database() {
    let port = Arc::new(
        FakeOverlayPort::new(ConfigSnapshot::default())
            .without_database()
            .with_block_unpriced(true),
    );
    let (status, body) = send(&port, Method::GET, SWITCH_PATH, None, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"enabled": true}));
    let disabled = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()).without_database());
    let (disabled_status, disabled_body) =
        send(&disabled, Method::GET, SWITCH_PATH, None, true).await;
    assert_eq!(disabled_status, StatusCode::OK);
    assert_eq!(disabled_body, serde_json::json!({"enabled": false}));
}

#[tokio::test]
async fn discount_patch_replaces_the_whole_map_and_publishes_after_saving() {
    let port = Arc::new(FakeOverlayPort::new(litellm_settings(serde_json::json!({
        "num_retries": 2,
        "cost_discount_config": {"anthropic": 0.2}
    }))));
    let (status, body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"openai": 0.5})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        serde_json::json!({
            "message": "Cost discount configuration updated successfully",
            "status": "success",
            "values": {"openai": 0.5}
        })
    );
    let saved = port.saved.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].values["litellm_settings"],
        serde_json::json!({"num_retries": 2, "cost_discount_config": {"openai": 0.5}})
    );
    let published = port.published.lock().unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].key, "cost_discount_config");
    assert_eq!(published[0].value, serde_json::json!({"openai": 0.5}));
}

#[tokio::test]
async fn patch_creates_litellm_settings_only_when_absent() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(
        &port,
        Method::PATCH,
        SWITCH_PATH,
        Some(serde_json::json!({"enabled": true})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"enabled": true}));
    let saved = port.saved.lock().unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].values["litellm_settings"],
        serde_json::json!({"block_requests_for_models_without_pricing": true})
    );
    let published = port.published.lock().unwrap();
    assert_eq!(published.len(), 1);
    assert_eq!(
        published[0].key,
        "block_requests_for_models_without_pricing"
    );
    let (runtime, body) = send(&port, Method::GET, SWITCH_PATH, None, true).await;
    assert_eq!(runtime, StatusCode::OK);
    assert_eq!(body, serde_json::json!({"enabled": true}));
}

#[tokio::test]
async fn patch_refuses_a_non_object_litellm_settings() {
    let port = Arc::new(FakeOverlayPort::new(snapshot(
        serde_json::json!({"litellm_settings": []}),
    )));
    let (status, body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"openai": 0.5})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body["detail"]["error"],
        "Failed to update cost discount config: litellm_settings is not a JSON object"
    );
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn storage_guard_runs_before_semantic_validation() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()).without_storage());
    let (status, body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"not-a-provider": 2.0})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["detail"]["error"], STORAGE_DISABLED);
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}

#[tokio::test]
async fn database_guard_runs_before_semantic_validation() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()).without_database());
    let (status, _body) = send(
        &port,
        Method::PATCH,
        MARGIN_PATH,
        Some(serde_json::json!({"nope": -1})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(port.saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_save_returns_the_prefixed_500_and_never_publishes() {
    let mut fake = FakeOverlayPort::new(ConfigSnapshot::default());
    fake.save_error = Some(ConfigOverlayPortError::DatabaseUnavailable);
    let port = Arc::new(fake);
    let (status, body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"openai": 0.5})),
        true,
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
async fn discount_validation_returns_the_litellm_bodies() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"openai": 2.0})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        serde_json::json!({"detail": "Discount for openai must be between 0 and 1 (0% to 100%)"})
    );
    let (provider_status, provider_body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"not-a-provider": 0.5})),
        true,
    )
    .await;
    assert_eq!(provider_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        provider_body,
        serde_json::json!({"detail": {"error": "Invalid provider(s): not-a-provider. Must be valid LiteLLM providers. See https://docs.litellm.ai/docs/providers for the full list."}})
    );
    assert!(port.saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn margin_validation_returns_the_litellm_bodies() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(
        &port,
        Method::PATCH,
        MARGIN_PATH,
        Some(serde_json::json!({"openai": {}})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        serde_json::json!({"detail": "Margin config for openai cannot be empty. Must include 'percentage' and/or 'fixed_amount'"})
    );
    let (high_status, high_body) = send(
        &port,
        Method::PATCH,
        MARGIN_PATH,
        Some(serde_json::json!({"openai": 11.0})),
        true,
    )
    .await;
    assert_eq!(high_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        high_body,
        serde_json::json!({"detail": "Margin percentage for openai must be between 0 and 10 (0% to 1000%)"})
    );
}

#[tokio::test]
async fn margin_patch_keeps_unknown_numeric_fields() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(
        &port,
        Method::PATCH,
        MARGIN_PATH,
        Some(serde_json::json!({"openai": {"percentage": 5.0, "mode": 1.0}})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["values"],
        serde_json::json!({"openai": {"mode": 1.0, "percentage": 5.0}})
    );
    assert_eq!(
        port.saved.lock().unwrap()[0].values["litellm_settings"]["cost_margin_config"],
        serde_json::json!({"openai": {"mode": 1.0, "percentage": 5.0}})
    );
}

#[tokio::test]
async fn decode_failures_use_the_fastapi_envelope_over_http() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(
        &port,
        Method::PATCH,
        DISCOUNT_PATH,
        Some(serde_json::json!({"openai": null})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        serde_json::json!({"detail": [{"type": "float_type", "loc": ["body", "openai"], "msg": "Input should be a valid number"}]})
    );
    assert!(port.saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unrepresentable_amounts_use_the_finite_money_400_before_saving() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(
        &port,
        Method::PATCH,
        MARGIN_PATH,
        Some(serde_json::json!({"openai": "nan"})),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        serde_json::json!({"detail": "Margin for openai must be a finite, representable number"})
    );
    assert!(port.saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_json_content_types_reach_the_body_decoder() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    assert_text_plain_body_is_untyped(&port).await;
    assert_untyped_body_is_untyped(&port).await;
    assert_null_bodies_follow_their_models(&port).await;
    assert!(port.saved.lock().unwrap().is_empty());
}

async fn assert_text_plain_body_is_untyped(port: &Arc<FakeOverlayPort>) {
    let (status, body) = send_bytes(
        port,
        Method::PATCH,
        DISCOUNT_PATH,
        br#"{"openai": 0.5}"#,
        Some("text/plain"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body,
        serde_json::json!({"detail": [{"type": "dict_type", "loc": ["body"], "msg": "Input should be a valid dictionary"}]})
    );
}

async fn assert_untyped_body_is_untyped(port: &Arc<FakeOverlayPort>) {
    let (status, body) = send_bytes(
        port,
        Method::PATCH,
        DISCOUNT_PATH,
        br#"{"openai": 0.5}"#,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["detail"][0]["type"], "dict_type",
        "FastAPI's strict content type leaves an untyped body to Pydantic as raw bytes"
    );
}

async fn assert_null_bodies_follow_their_models(port: &Arc<FakeOverlayPort>) {
    let (status, body) = send_bytes(
        port,
        Method::PATCH,
        DISCOUNT_PATH,
        b"null",
        Some("application/json"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "dict_type");
    let (switch_status, switch_body) = send_bytes(
        port,
        Method::PATCH,
        SWITCH_PATH,
        b"null",
        Some("application/json"),
    )
    .await;
    assert_eq!(switch_status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(switch_body["detail"][0]["type"], "model_attributes_type");
}

#[tokio::test]
async fn unauthenticated_requests_change_nothing() {
    let port = Arc::new(FakeOverlayPort::new(ConfigSnapshot::default()));
    let (status, body) = send(&port, Method::GET, DISCOUNT_PATH, None, false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.get("error").is_some());
    let (patch_status, _body) = send(
        &port,
        Method::PATCH,
        SWITCH_PATH,
        Some(serde_json::json!({"enabled": true})),
        false,
    )
    .await;
    assert_eq!(patch_status, StatusCode::UNAUTHORIZED);
    assert!(port.saved.lock().unwrap().is_empty());
    assert!(port.published.lock().unwrap().is_empty());
}
