use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use tower::ServiceExt as _;

use super::REQUEST_BODY;
use crate::api::anthropic_messages_routes::handler::{GATEWAY_PATH, MESSAGES_PATH};
use crate::routes::router;
use crate::routes::tests::state_for;

#[rstest]
#[case::ordinary_missing(
    MESSAGES_PATH,
    None,
    StatusCode::UNAUTHORIZED,
    "auth_error",
    (Some("None"), "Authentication Error, No api key passed in.")
)]
#[case::gateway_missing(
    GATEWAY_PATH,
    None,
    StatusCode::UNAUTHORIZED,
    "auth_error",
    (Some("None"), "Authentication Error, No api key passed in.")
)]
#[case::ordinary_invalid(
    MESSAGES_PATH,
    Some("sk-wrong"),
    StatusCode::BAD_REQUEST,
    "no_db_connection",
    (None, "No connected db.")
)]
#[case::gateway_invalid(
    GATEWAY_PATH,
    Some("sk-wrong"),
    StatusCode::BAD_REQUEST,
    "no_db_connection",
    (None, "No connected db.")
)]
#[tokio::test]
async fn server_router_rejects_missing_and_invalid_keys(
    #[case] path: &str,
    #[case] key: Option<&str>,
    #[case] status: StatusCode,
    #[case] error_type: &str,
    #[case] expected: (Option<&str>, &str),
) {
    let (param, message) = expected;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-route-test\n  enable_claude_code_gateway: true\n")
    .unwrap();
    let application = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let mut request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("anthropic-version", "2023-06-01");
    if let Some(presented) = key {
        request = request.header("x-api-key", presented);
    }
    let response = application
        .oneshot(request.body(Body::from(REQUEST_BODY)).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["type"], error_type);
    assert_eq!(body["error"]["code"], status.as_u16().to_string());
    assert_eq!(body["error"]["param"], JsonValue::from(param));
    assert_eq!(body["error"]["message"], message);
}

// LiteLLM runs the alias's enable guard before its auth dependency, so a disabled gateway answers its 404 without a key
#[rstest]
#[case::gateway_disabled(
    GATEWAY_PATH,
    StatusCode::NOT_FOUND,
    "/detail",
    "Claude Code gateway is not enabled"
)]
#[case::ordinary_still_authenticates(
    MESSAGES_PATH,
    StatusCode::UNAUTHORIZED,
    "/error/message",
    "Authentication Error, No api key passed in."
)]
#[tokio::test]
async fn a_disabled_gateway_answers_before_authentication(
    #[case] path: &str,
    #[case] status: StatusCode,
    #[case] pointer: &str,
    #[case] expected: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-route-test\n")
    .unwrap();
    let application = router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("anthropic-version", "2023-06-01");
    let response = application
        .oneshot(request.body(Body::from(REQUEST_BODY)).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.pointer(pointer).unwrap(), expected);
}
