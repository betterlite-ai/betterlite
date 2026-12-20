use std::sync::Arc;

use axum::http::{Method, StatusCode};
use rstest::rstest;

use super::support::*;
use crate::api::anthropic_messages_routes::handler::{GATEWAY_PATH, MESSAGES_PATH};

fn normal_reply() -> DispatchReply {
    DispatchReply::Message {
        body: message_body("gpt-4o"),
        hidden: hidden(),
    }
}

#[rstest]
#[case::messages_path(MESSAGES_PATH)]
#[case::gateway_path(GATEWAY_PATH)]
#[tokio::test]
async fn gateway_and_auth_rejections(#[case] path: &str) {
    let harness = harness(normal_reply());
    let answer = send(
        &harness.router(),
        request(Method::POST, path, Some(&messages_body(None)), false),
    )
    .await;
    let body = answer.json();
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "auth_error");
    assert_eq!(body["error"]["param"], "None");
    assert_eq!(body["error"]["code"], "401");
    assert_eq!(
        body["error"]["message"],
        "Authentication Error, No api key passed in."
    );
    assert!(harness.dispatch.calls().is_empty());

    let events = new_events();
    let disabled_settings = settings_from(
        &config("general_settings:\n  master_key: sk-route-test\n"),
        &events,
    );
    let hooks = FakeHooks::passthrough(Arc::clone(&events));
    let disabled = harness_with(
        normal_reply(),
        hooks,
        disabled_settings,
        None,
        Some("messages-test".to_owned()),
    );
    let router = disabled.router();
    let gateway = send(
        &router,
        request(Method::POST, GATEWAY_PATH, Some(&messages_body(None)), true),
    )
    .await;
    assert_eq!(gateway.status, StatusCode::NOT_FOUND);
    assert_eq!(
        gateway.json()["detail"],
        "Claude Code gateway is not enabled"
    );
    assert!(disabled.dispatch.calls().is_empty());
    let ordinary = send(
        &router,
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(ordinary.status, StatusCode::OK);
    assert_eq!(disabled.dispatch.calls().len(), 1);
}

#[tokio::test]
async fn gateway_false_is_the_same_404() {
    let events = new_events();
    let disabled_settings = settings_from(
        &config(
            "general_settings:\n  master_key: sk-route-test\n  enable_claude_code_gateway: false\n",
        ),
        &events,
    );
    let hooks = FakeHooks::passthrough(Arc::clone(&events));
    let disabled = harness_with(
        normal_reply(),
        hooks,
        disabled_settings,
        None,
        Some("messages-test".to_owned()),
    );
    let answer = send(
        &disabled.router(),
        request(Method::POST, GATEWAY_PATH, Some(&messages_body(None)), true),
    )
    .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(
        answer.json()["detail"],
        "Claude Code gateway is not enabled"
    );
    assert!(disabled.dispatch.calls().is_empty());
}
