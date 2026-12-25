use std::sync::Arc;

use axum::http::{Method, StatusCode};

use super::support::{
    CALL_ID, DispatchReply, DuringReply, FakeHooks, Harness, config, harness, harness_with, hidden,
    message_body, messages_body, new_events, request, send, settings, settings_from,
};
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;

async fn posted(harness: &Harness) -> StatusCode {
    let asked = request(
        Method::POST,
        MESSAGES_PATH,
        Some(&messages_body(None)),
        true,
    );
    send(&harness.router(), asked).await.status
}

fn answered() -> DispatchReply {
    DispatchReply::Message {
        body: message_body("gpt-4o"),
        hidden: hidden(),
    }
}

// the pre-call's state carries CALL_ID, so the hook got the request's own state and not a fresh one
fn handed_the_requests_state(harness: &Harness) {
    assert_eq!(
        harness.hooks.failure_states(),
        vec![Some(CALL_ID.to_owned())]
    );
}

#[tokio::test]
async fn messages_failure_log_a_failed_call_hands_the_hook_the_requests_state() {
    let harness = harness(DispatchReply::Ordinary {
        status: Some(503),
        message: "unavailable",
        timeout: None,
    });
    assert_eq!(posted(&harness).await, StatusCode::SERVICE_UNAVAILABLE);
    handed_the_requests_state(&harness);
}

#[tokio::test]
async fn messages_failure_log_a_server_context_error_hands_the_hook_the_requests_state() {
    let harness = harness(DispatchReply::Context {
        status: 500,
        message: "bad-context",
    });
    assert_eq!(posted(&harness).await, StatusCode::INTERNAL_SERVER_ERROR);
    handed_the_requests_state(&harness);
}

#[tokio::test]
async fn messages_failure_log_a_during_call_hook_error_hands_the_hook_the_requests_state() {
    let events = new_events();
    let hooks = FakeHooks::new(
        Arc::clone(&events),
        DuringReply::Other("hook failed".to_owned()),
    );
    let harness = harness_with(
        answered(),
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    assert_eq!(posted(&harness).await, StatusCode::INTERNAL_SERVER_ERROR);
    handed_the_requests_state(&harness);
}

#[tokio::test]
async fn messages_failure_log_an_oversized_answer_hands_the_hook_the_requests_state() {
    let events = new_events();
    let loaded =
        config("general_settings:\n  master_key: sk-route-test\n  max_response_size_mb: 0\n");
    let harness = harness_with(
        answered(),
        FakeHooks::passthrough(Arc::clone(&events)),
        settings_from(&loaded, &events),
        None,
        Some("messages-test".to_owned()),
    );
    assert_eq!(posted(&harness).await, StatusCode::BAD_REQUEST);
    handed_the_requests_state(&harness);
}
