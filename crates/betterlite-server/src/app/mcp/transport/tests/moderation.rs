use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use rstest::rstest;

use super::{READER_CALL, master_key_config, mount_reader, send, state_for, text};
use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};

#[rstest]
#[case::http(
    ProxyHookError::Http {
        status: 400,
        detail: r#"{"error":"Moderation blocked output","moderation_result":{"provider_response":"private"}}"#.to_owned(),
    },
    "Error: Moderation blocked output"
)]
#[case::guardrail(
    ProxyHookError::GuardrailRaised {
        message: "Disallowed output".to_owned(),
        guardrail_name: Some("fixture".to_owned()),
        status: 400,
        blocked_content: true,
    },
    "Error: Guardrail violation - Disallowed output"
)]
#[tokio::test]
async fn reports_public_guardrail_error(#[case] error: ProxyHookError, #[case] expected: &str) {
    let state = state_for(&master_key_config());
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_during(Err(error));
    install_hooks_service(&state.shared.proxy_logging, hooks);
    let (app, mut tasks) = mount_reader(&state).await;
    let response = send(&app, "/mcp/", READER_CALL).await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = text(response).await;
    assert!(payload.contains(expected), "{payload}");
    assert!(payload.contains(r#""isError":true"#), "{payload}");
    assert!(!payload.contains("moderation_result"), "{payload}");
    assert!(!payload.contains("provider_response"), "{payload}");
    assert!(!payload.contains("done reading"), "{payload}");
    tasks.shutdown().await;
}
