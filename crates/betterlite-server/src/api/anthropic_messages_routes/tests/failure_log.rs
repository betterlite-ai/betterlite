use std::sync::Arc;

use axum::http::StatusCode;

use super::support::{
    CALL_ID, DispatchReply, DuringReply, FakeHooks, Harness, config, harness, harness_with,
    message_reply, new_events, posted, settings, settings_from,
};
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::drain_tasks;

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
    let seen = record_failures(&harness.server);
    assert_eq!(posted(&harness).await, StatusCode::SERVICE_UNAVAILABLE);
    handed_the_requests_state(&harness);
    // the wrapper logged the failed call once on the same state, before the hook ran
    drain_tasks(&harness.server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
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
        message_reply("gpt-4o"),
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    let seen = record_failures(&harness.server);
    assert_eq!(posted(&harness).await, StatusCode::INTERNAL_SERVER_ERROR);
    handed_the_requests_state(&harness);
    // a during-call hook failure never reached the wrapper, so no call failure is logged
    drain_tasks(&harness.server).await;
    assert!(seen.call_ids().is_empty());
}

#[tokio::test]
async fn messages_failure_log_an_oversized_answer_hands_the_hook_the_requests_state() {
    let events = new_events();
    let loaded =
        config("general_settings:\n  master_key: sk-route-test\n  max_response_size_mb: 0\n");
    let harness = harness_with(
        message_reply("gpt-4o"),
        FakeHooks::passthrough(Arc::clone(&events)),
        settings_from(&loaded, &events),
        None,
        Some("messages-test".to_owned()),
    );
    assert_eq!(posted(&harness).await, StatusCode::BAD_REQUEST);
    handed_the_requests_state(&harness);
}
