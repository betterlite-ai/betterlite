use std::collections::BTreeSet;

use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;

use crate::context::GatewayTarget;
use crate::errors::HarnessError;
use crate::session::validation::ValidationError;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::error::SessionRuntimeError;
use crate::session_runtime::registry::check_resume;
use crate::types::{Capabilities, Capability, Harness, PermissionMode};

use super::support::{EndpointLog, Recording, build, config, object, settings};

#[test]
fn new_rejects_an_invalid_config_before_touching_the_handler_or_endpoint() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut broken = settings();
    broken.permissions = PermissionMode::Edit;
    let error = build(Harness::Codex, &broken, &recording, &endpoints, None)
        .err()
        .unwrap();
    assert!(matches!(
        error,
        SessionRuntimeError::Validation(ValidationError::PermissionUnsupported {
            harness: Harness::Codex,
            permission: PermissionMode::Edit,
            ..
        })
    ));
    assert!(recording.calls().is_empty());
    assert_eq!(endpoints.opens(), 0);
}

#[test]
fn check_resume_rejects_an_id_the_harness_cannot_resume() {
    let without_resume = Capabilities {
        supported: BTreeSet::new(),
        permission_modes: BTreeSet::new(),
    };
    let error = check_resume(Harness::Codex, &without_resume, Some("saved")).unwrap_err();
    assert!(matches!(
        error,
        HarnessError::CapabilityUnsupported {
            harness: Harness::Codex,
            capability: Capability::Resume
        }
    ));
    check_resume(Harness::Codex, &without_resume, None).unwrap();
    let with_resume = Capabilities {
        supported: BTreeSet::from([Capability::Resume]),
        permission_modes: BTreeSet::new(),
    };
    check_resume(Harness::Codex, &with_resume, Some("saved")).unwrap();
}

#[test]
fn new_builds_a_fresh_context_from_the_config() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        Some("saved-id"),
    )
    .unwrap();
    assert_eq!(session.ctx.harness, Harness::ClaudeCode);
    assert_eq!(session.ctx.session_id.len(), 32);
    assert_eq!(session.ctx.settings.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        session.state().native_session_id.as_deref(),
        Some("saved-id")
    );
    let other = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    assert_ne!(session.ctx.session_id, other.ctx.session_id);
    assert!(recording.calls().is_empty());
    assert_eq!(endpoints.opens(), 0);
}

#[test]
fn new_checks_the_environment_before_any_io() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut without_model = settings();
    without_model.model = None;
    let error = build(
        Harness::DeepAgents,
        &without_model,
        &recording,
        &endpoints,
        None,
    )
    .err()
    .unwrap();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::OptionsMismatch {
            given: "SessionSettings.model",
            harness: Harness::DeepAgents,
            ..
        })
    ));
    assert!(recording.calls().is_empty());
    assert_eq!(endpoints.opens(), 0);
}

#[test]
fn new_rejects_ask_without_an_approval_handler_when_not_interactive() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut ask = settings();
    ask.permissions = PermissionMode::Ask;
    let error = AsyncSession::new(
        config(Harness::DeepAgents, ask),
        recording.handler(),
        endpoints.fake(),
        None,
        false,
    )
    .err()
    .unwrap();
    assert!(matches!(
        error,
        SessionRuntimeError::Validation(ValidationError::ApprovalRequired)
    ));
    assert!(recording.calls().is_empty());
    assert_eq!(endpoints.opens(), 0);
}

#[rstest]
#[case::claude_code(Harness::ClaudeCode, 1)]
#[case::codex(Harness::Codex, 1)]
#[case::opencode(Harness::OpenCode, 1)]
#[case::deepagents(Harness::DeepAgents, 0)]
#[tokio::test]
async fn start_opens_a_model_endpoint_only_for_harnesses_that_use_one(
    #[case] harness: Harness,
    #[case] opens: usize,
) {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(harness, &settings(), &recording, &endpoints, None).unwrap();
    session.start().await.unwrap();
    assert_eq!(endpoints.opens(), opens);
    assert_eq!(session.ctx.endpoint.is_some(), opens > 0);
}

#[tokio::test]
async fn start_calls_the_handler_without_resuming_a_fresh_session() {
    let recording = Recording::default();
    recording.set_native(Some("handler-id"));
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
    assert_eq!(recording.calls(), ["start"]);
    let sent = endpoints.requests();
    assert_eq!(sent.len(), 1);
    let request = sent.first().unwrap();
    assert_eq!(request.harness, Harness::ClaudeCode);
    assert_eq!(request.model.as_deref(), Some("gpt-4o"));
}

#[tokio::test]
async fn start_hands_the_configured_route_to_the_endpoint() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut route = settings();
    route.gateway = Some(GatewayTarget {
        api_base: "https://gateway.test".to_owned(),
        api_key: SecretString::from("sk-gateway".to_owned()),
    });
    route.api_key = Some(SecretString::from("sk-session".to_owned()));
    route.api_base = Some("https://api.test".to_owned());
    route.metadata = object("{\"trace\": \"session-1\"}");
    let mut session = build(Harness::ClaudeCode, &route, &recording, &endpoints, None).unwrap();
    session.start().await.unwrap();
    let sent = endpoints.requests();
    assert_eq!(sent.len(), 1);
    let request = sent.first().unwrap();
    let gateway = request.gateway.as_ref().unwrap();
    assert_eq!(gateway.api_base, "https://gateway.test");
    assert_eq!(gateway.api_key.expose_secret(), "sk-gateway");
    assert_eq!(
        request.api_key.as_ref().unwrap().expose_secret(),
        "sk-session"
    );
    assert_eq!(request.api_base.as_deref(), Some("https://api.test"));
    assert_eq!(request.metadata, object("{\"trace\": \"session-1\"}"));
}

#[tokio::test]
async fn start_resumes_from_the_id_the_session_was_built_with() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        Some("resume-1"),
    )
    .unwrap();
    session.start().await.unwrap();
    assert_eq!(recording.calls(), ["start", "resume:resume-1"]);
}

#[tokio::test]
async fn start_resumes_after_an_interrupt_even_without_a_resume_from() {
    let recording = Recording::default();
    recording.set_native(Some("live-id"));
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    session.interrupt().await;
    session.start().await.unwrap();
    assert_eq!(recording.calls(), ["stop", "start", "resume:live-id"]);
}

#[tokio::test]
async fn a_failed_start_closes_the_endpoint_and_leaves_the_session_unstarted() {
    let recording = Recording::default();
    recording.set_fail_start(true);
    let endpoints = EndpointLog::default();
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    let error = session.start().await.unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::TurnFailed { ref reason }) if reason == "start failed"
    ));
    assert_eq!(endpoints.opens(), 1);
    assert_eq!(endpoints.stops(), 1);
    assert!(session.ctx.endpoint.is_none());
    recording.set_fail_start(false);
    session.start().await.unwrap();
    assert_eq!(endpoints.opens(), 2);
    assert!(session.ctx.endpoint.is_some());
    assert_eq!(recording.calls(), ["start", "start"]);
}

#[tokio::test]
async fn a_second_start_is_a_no_op_and_a_closed_session_refuses_to_start() {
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
    session.start().await.unwrap();
    assert_eq!(recording.calls(), ["start"]);
    assert_eq!(endpoints.opens(), 1);
    session.close().await;
    let error = session.start().await.unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::Harness(HarnessError::SessionClosed)
    ));
}

#[tokio::test]
async fn an_endpoint_open_failure_leaves_the_session_unstarted() {
    let recording = Recording::default();
    let endpoints = EndpointLog::default();
    endpoints.set_fail_open(true);
    let mut session = build(
        Harness::ClaudeCode,
        &settings(),
        &recording,
        &endpoints,
        None,
    )
    .unwrap();
    let error = session.start().await.unwrap_err();
    assert!(matches!(error, SessionRuntimeError::Endpoint { .. }));
    assert!(recording.calls().is_empty());
    assert!(session.ctx.endpoint.is_none());
    endpoints.set_fail_open(false);
    session.start().await.unwrap();
    assert_eq!(recording.calls(), ["start"]);
}

#[tokio::test]
async fn opening_an_endpoint_that_is_already_held_keeps_the_held_one() {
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
    session.open_endpoint().await.unwrap();
    session.open_endpoint().await.unwrap();
    assert_eq!(endpoints.opens(), 1);
    assert!(session.ctx.endpoint.is_some());
}
