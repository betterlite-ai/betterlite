use secrecy::SecretString;

use crate::agent_api::error::AgentBuildError;
use crate::agent_api::session::aagent_session;
use crate::errors::HarnessError;
use crate::options::{ClaudeCodeOptions, HarnessOptions};
use crate::session::BuildError;
use crate::session::routing::{ProxySettings, RouteError};
use crate::session::validation::ValidationError;
use crate::session_runtime::error::SessionRuntimeError;
use crate::types::{Harness, PermissionMode};

use super::support::{Fixture, build_error, settings};

#[test]
fn session_builds_an_unstarted_session_without_a_handler_call() {
    let fixture = Fixture::default();
    let session = aagent_session(fixture.session(settings())).unwrap();
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
    assert!(!session.closed);
    assert!(session.results.is_empty());
}

#[test]
fn session_builds_through_build_config() {
    let fixture = Fixture::default();
    let mut routed = settings();
    routed.model = Some("litellm_proxy/gpt-4o".to_owned());
    routed.api_base = Some("https://proxy.example/".to_owned());
    routed.api_key = Some(SecretString::from("sk-test".to_owned()));
    let session = aagent_session(fixture.session(routed)).unwrap();
    let built = &session.config.parameters.settings;
    assert_eq!(built.model.as_deref(), Some("gpt-4o"));
    let gateway = built.gateway.as_ref().unwrap();
    assert_eq!(gateway.api_base, "https://proxy.example");
}

#[test]
fn session_returns_a_build_error_before_any_handler_call() {
    let fixture = Fixture::default();
    let proxy = ProxySettings {
        use_litellm_proxy: true,
        api_base: None,
        api_key: None,
    };
    let error = build_error(aagent_session(fixture.session_with(settings(), proxy)));
    assert!(matches!(
        error,
        AgentBuildError::Build(BuildError::Route(RouteError::MissingBase))
    ));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[test]
fn session_returns_a_validation_error_before_any_handler_call() {
    let fixture = Fixture::default();
    let mut invalid = settings();
    invalid.max_turns = Some(0);
    let error = build_error(aagent_session(fixture.session(invalid)));
    assert!(matches!(
        error,
        AgentBuildError::Session(SessionRuntimeError::Validation(ValidationError::MaxTurns))
    ));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[test]
fn session_returns_an_option_error_before_any_handler_call() {
    let fixture = Fixture::default();
    let mut mismatched = settings();
    mismatched.options = Some(HarnessOptions::ClaudeCode(ClaudeCodeOptions::default()));
    let error = build_error(aagent_session(fixture.session(mismatched)));
    assert!(matches!(
        error,
        AgentBuildError::Session(SessionRuntimeError::Validation(ValidationError::Harness(
            HarnessError::OptionsMismatch {
                harness: Harness::DeepAgents,
                ..
            }
        )))
    ));
    assert!(fixture.recording.calls().is_empty());
}

#[test]
fn session_reports_a_missing_model_before_any_handler_call() {
    let fixture = Fixture::default();
    let mut without_model = settings();
    without_model.model = None;
    let error = build_error(aagent_session(fixture.session(without_model)));
    assert!(matches!(
        error,
        AgentBuildError::Session(SessionRuntimeError::Harness(
            HarnessError::OptionsMismatch {
                given: "SessionSettings.model",
                harness: Harness::DeepAgents,
                ..
            }
        ))
    ));
    assert!(fixture.recording.calls().is_empty());
}

#[test]
fn session_is_interactive_so_ask_needs_no_callback() {
    let fixture = Fixture::default();
    let mut ask = settings();
    ask.permissions = PermissionMode::Ask;
    let session = aagent_session(fixture.session(ask)).unwrap();
    assert!(!session.closed);
    assert!(fixture.recording.calls().is_empty());
}
