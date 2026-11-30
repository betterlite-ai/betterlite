use rstest::rstest;

use crate::agent_api::args::StateInput;
use crate::agent_api::error::AgentBuildError;
use crate::agent_api::session::{aagent_resume, aagent_session};
use crate::errors::HarnessError;
use crate::types::{Harness, PermissionMode};

use super::support::{Fixture, build_error, harness_state, settings};

#[rstest]
#[case::claude_code(Harness::ClaudeCode)]
#[case::codex(Harness::Codex)]
#[case::opencode(Harness::OpenCode)]
#[case::deepagents(Harness::DeepAgents)]
#[test]
fn resume_builds_the_state_harness(#[case] harness: Harness) {
    let fixture = Fixture::default();
    let state = harness_state(harness, Some("native-1"), Some("gpt-4o"));
    let session = aagent_resume(fixture.resume(StateInput::from(state), settings())).unwrap();
    assert_eq!(session.config.harness, harness);
    assert!(fixture.recording.calls().is_empty());
}

#[rstest]
#[case::missing(None)]
#[case::empty(Some(""))]
#[test]
fn resume_without_a_native_id_is_rejected_before_build_config(
    #[case] native_session_id: Option<&str>,
) {
    let fixture = Fixture::default();
    let state = harness_state(Harness::DeepAgents, native_session_id, None);
    let mut unroutable = settings();
    unroutable.model = Some("litellm_proxy/gpt-4o".to_owned());
    let error = build_error(aagent_resume(
        fixture.resume(StateInput::from(state), unroutable),
    ));
    assert_eq!(
        error.to_string(),
        "State has no native session id to resume"
    );
    assert!(matches!(error, AgentBuildError::NoNativeId));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[test]
fn resume_with_unreadable_bytes_returns_a_state_error() {
    let fixture = Fixture::default();
    let mut unroutable = settings();
    unroutable.model = Some("litellm_proxy/gpt-4o".to_owned());
    let bytes = b"not json".to_vec();
    let error = build_error(aagent_resume(
        fixture.resume(StateInput::from(bytes), unroutable),
    ));
    assert!(matches!(
        error,
        AgentBuildError::State(HarnessError::StateIncompatible { .. })
    ));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[test]
fn resume_uses_the_state_model_only_when_the_caller_gave_none() {
    let fixture = Fixture::default();
    let state = harness_state(Harness::DeepAgents, Some("native-1"), Some("state-model"));
    let mut without_model = settings();
    without_model.model = None;
    let session = aagent_resume(fixture.resume(StateInput::from(state), without_model)).unwrap();
    let model = session.config.parameters.settings.model.clone();
    assert_eq!(model.as_deref(), Some("state-model"));
}

#[test]
fn resume_keeps_the_callers_model() {
    let fixture = Fixture::default();
    let state = harness_state(Harness::DeepAgents, Some("native-1"), Some("state-model"));
    let session = aagent_resume(fixture.resume(StateInput::from(state), settings())).unwrap();
    let model = session.config.parameters.settings.model.clone();
    assert_eq!(model.as_deref(), Some("gpt-4o"));
}

#[test]
fn resume_accepts_state_bytes() {
    let fixture = Fixture::default();
    let state = harness_state(Harness::DeepAgents, Some("native-1"), Some("gpt-4o"));
    let bytes = state.dumps().unwrap();
    let mut without_model = settings();
    without_model.model = None;
    let session = aagent_resume(fixture.resume(StateInput::from(bytes), without_model)).unwrap();
    let restored = session.state();
    assert_eq!(restored.native_session_id.as_deref(), Some("native-1"));
    assert_eq!(restored.model.as_deref(), Some("gpt-4o"));
}

#[tokio::test]
async fn resume_of_a_detached_state_resumes_the_native_session() {
    let first = Fixture::default();
    first.recording.set_native(Some("native-123"));
    let mut detached = aagent_session(first.session(settings())).unwrap();
    detached.start().await.unwrap();
    let bytes = detached.detach().await.dumps().unwrap();
    let resumed = Fixture::default();
    let mut without_model = settings();
    without_model.model = None;
    let mut session =
        aagent_resume(resumed.resume(StateInput::from(bytes), without_model)).unwrap();
    session.start().await.unwrap();
    assert_eq!(
        resumed.recording.calls(),
        vec!["start".to_owned(), "resume:native-123".to_owned()]
    );
    let model = session.config.parameters.settings.model.clone();
    assert_eq!(model.as_deref(), Some("gpt-4o"));
}

#[test]
fn resume_is_interactive_so_ask_needs_no_callback() {
    let fixture = Fixture::default();
    let state = harness_state(Harness::DeepAgents, Some("native-1"), Some("gpt-4o"));
    let mut ask = settings();
    ask.permissions = PermissionMode::Ask;
    let session = aagent_resume(fixture.resume(StateInput::from(state), ask)).unwrap();
    assert!(!session.closed);
    assert!(fixture.recording.calls().is_empty());
}
