#![cfg(test)]

use axum::http::StatusCode;

use super::support::{FakeCloudZero, admin, call, get_request, post_request, put_request};

const DECRYPT_FAILED: &str =
    "Failed to decrypt CloudZero API key. Check your salt key configuration.";

#[tokio::test]
async fn decrypt_get_settings_failure_is_a_server_error() {
    let fake = FakeCloudZero::with_decrypt_failure();
    let reply = call(
        &fake.state(),
        get_request("/cloudzero/settings", Some(admin())),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail(), DECRYPT_FAILED);
}

#[tokio::test]
async fn decrypt_update_settings_failure_is_a_server_error() {
    let fake = FakeCloudZero::with_decrypt_failure();
    let reply = call(
        &fake.state(),
        put_request(
            "/cloudzero/settings",
            Some(admin()),
            r#"{"connection_id": "connection-2"}"#,
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail(), DECRYPT_FAILED);
    assert!(fake.written().is_none());
}

#[tokio::test]
async fn decrypt_export_failure_is_wrapped() {
    let fake = FakeCloudZero::with_decrypt_failure();
    let reply = call(
        &fake.state(),
        post_request("/cloudzero/export", Some(admin()), "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail(),
        format!("Failed to perform CloudZero export: {DECRYPT_FAILED}")
    );
    assert!(fake.export_calls().is_empty());
}
