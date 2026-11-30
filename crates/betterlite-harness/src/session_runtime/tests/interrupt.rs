use crate::errors::HarnessError;
use crate::session_runtime::error::SessionRuntimeError;
use crate::types::Harness;

use super::support::{EndpointLog, Recording, build, settings};

#[tokio::test]
async fn interrupt_saves_the_handlers_native_id_and_relaunches_with_resume() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    recording.set_native(Some("live-id"));
    session.interrupt().await;
    recording.set_native(None);
    session.ensure_ready().await.unwrap();
    assert_eq!(
        recording.calls(),
        ["start", "stop", "start", "resume:live-id"]
    );
}

#[tokio::test]
async fn interrupt_keeps_the_saved_id_when_the_handler_reports_none() {
    let recording = Recording::default();
    recording.set_native(Some("live-id"));
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        Some("saved-id"),
    )
    .unwrap();
    session.interrupt().await;
    recording.set_native(None);
    session.interrupt().await;
    assert_eq!(recording.calls(), ["stop", "stop"]);
    assert_eq!(
        session.state().native_session_id.as_deref(),
        Some("live-id")
    );
}

#[tokio::test]
async fn interrupt_swallows_a_failing_handler_stop() {
    let recording = Recording::default();
    recording.set_fail_stop(true);
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    session.interrupt().await;
    assert_eq!(recording.calls(), ["start", "stop"]);
    recording.set_fail_stop(false);
    session.ensure_ready().await.unwrap();
    assert_eq!(recording.calls(), ["start", "stop", "start"]);
}

#[tokio::test]
async fn a_failed_relaunch_keeps_restart_needed_for_the_next_ensure_ready() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    recording.set_native(Some("live-id"));
    session.interrupt().await;
    recording.set_fail_resume(true);
    let error = session.ensure_ready().await.unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::TurnFailed { ref reason }) if reason == "resume failed"
    ));
    recording.set_fail_resume(false);
    session.ensure_ready().await.unwrap();
    assert_eq!(
        recording.calls(),
        [
            "start",
            "stop",
            "start",
            "resume:live-id",
            "start",
            "resume:live-id"
        ]
    );
}

#[tokio::test]
async fn ensure_ready_starts_an_unstarted_session() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.ensure_ready().await.unwrap();
    assert_eq!(recording.calls(), ["start"]);
    assert_eq!(endpoints.opens(), 1);
}

#[tokio::test]
async fn ensure_ready_does_not_relaunch_a_session_that_did_not_interrupt() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    recording.set_native(Some("live-id"));
    session.ensure_ready().await.unwrap();
    assert_eq!(recording.calls(), ["start"]);
    assert_eq!(endpoints.opens(), 1);
}

#[tokio::test]
async fn ensure_ready_refuses_a_closed_session() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.close().await;
    let error = session.ensure_ready().await.unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::SessionClosed)
    ));
}

#[tokio::test]
async fn ensure_ready_refuses_a_session_closed_after_it_started() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    session.close().await;
    let error = session.ensure_ready().await.unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::SessionClosed)
    ));
    assert_eq!(recording.calls(), ["start", "stop"]);
}

#[tokio::test]
async fn close_stops_the_handler_and_the_endpoint_once() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    session.close().await;
    assert_eq!(recording.calls(), ["start", "stop"]);
    assert_eq!(endpoints.stops(), 1);
    assert!(session.ctx.endpoint.is_none());
    session.close().await;
    assert_eq!(recording.calls(), ["start", "stop"]);
    assert_eq!(endpoints.stops(), 1);
}

#[tokio::test]
async fn close_of_a_never_started_session_leaves_the_handler_alone() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::DeepAgents,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.close().await;
    assert!(recording.calls().is_empty());
    assert_eq!(endpoints.stops(), 0);
}

#[tokio::test]
async fn close_survives_a_failing_handler_and_endpoint_stop() {
    let recording = Recording::default();
    recording.set_fail_stop(true);
    let endpoints = EndpointLog::default();
    endpoints.set_fail_stop(true);
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.start().await.unwrap();
    session.close().await;
    assert_eq!(recording.calls(), ["start", "stop"]);
    assert_eq!(endpoints.stops(), 1);
    assert!(session.ctx.endpoint.is_none());
}
