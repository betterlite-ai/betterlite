use futures_util::stream;

use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::agent_api::run::{RunSession as _, arun_agent, collect_result};
use crate::agent_api::session::aagent_session;
use crate::errors::HarnessError;
use crate::events::{Decision, Event};
use crate::session::validation::ValidationError;
use crate::session_runtime::error::SessionRuntimeError;
use crate::types::{JsonObject, PermissionMode, StopReason};

use super::support::{
    Fixture, Outcome, approval, missing_runtime, result_with, run_error, settings, text, tool_call,
};

#[tokio::test]
async fn arun_returns_the_done_result() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("hello"));
    fixture.plan.push_event(tool_call("read"));
    let mut session = aagent_session(fixture.session(settings())).unwrap();
    let result = session.arun("hi".to_owned()).await.unwrap();
    assert_eq!(result.text, "hello");
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(result.events.len(), 2);
    assert_eq!(session.results.len(), 1);
}

#[tokio::test]
async fn arun_returns_the_output_error_that_follows_done() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("hello"));
    fixture.plan.set_outcome(Outcome {
        final_text: None,
        output_json: Some("not json".to_owned()),
    });
    let mut schema = settings();
    schema.output_schema = Some(JsonObject::new());
    let mut session = aagent_session(fixture.session(schema)).unwrap();
    let error = run_error(session.arun("hi".to_owned()).await);
    assert!(matches!(
        &error,
        AgentRunError::Session(SessionRuntimeError::Harness(HarnessError::OutputInvalid {
            result: Some(_),
            ..
        }))
    ));
    assert_eq!(session.results.len(), 1);
}

#[tokio::test]
async fn arun_denies_an_approval_without_a_handler() {
    let fixture = Fixture::default();
    fixture.plan.push_event(approval("write"));
    let result = arun_agent(fixture.run("hi", settings())).await.unwrap();
    let [Event::Approval(recorded)] = result.events.as_slice() else {
        panic!("the result did not record the approval");
    };
    let Some(Decision::Deny { reason }) = recorded.decision.get() else {
        panic!("the approval was not denied");
    };
    assert_eq!(reason.as_str(), "no approval handler");
}

#[tokio::test]
async fn collect_returns_no_result_when_the_stream_ends_without_done() {
    let items: Vec<Result<Event, SessionRuntimeError>> = Vec::new();
    let error = run_error(collect_result(stream::iter(items)).await);
    assert_eq!(error.to_string(), "turn ended without a result");
    assert!(matches!(error, AgentRunError::NoResult));
}

#[tokio::test]
async fn collect_keeps_the_last_done_result() {
    let items: Vec<Result<Event, SessionRuntimeError>> = vec![
        Ok(Event::Done {
            result: result_with("first"),
        }),
        Ok(Event::Done {
            result: result_with("second"),
        }),
    ];
    let result = collect_result(stream::iter(items)).await.unwrap();
    assert_eq!(result.text, "second");
}

#[tokio::test]
async fn collect_returns_the_error_that_follows_a_done() {
    let items = vec![
        Ok(Event::Done {
            result: result_with("first"),
        }),
        Err(SessionRuntimeError::TurnRunning),
    ];
    let error = run_error(collect_result(stream::iter(items)).await);
    assert!(matches!(
        error,
        AgentRunError::Session(SessionRuntimeError::TurnRunning)
    ));
}

#[tokio::test]
async fn arun_agent_builds_a_non_interactive_session() {
    let fixture = Fixture::default();
    let mut ask = settings();
    ask.permissions = PermissionMode::Ask;
    let error = run_error(arun_agent(fixture.run("hi", ask)).await);
    assert!(matches!(
        error,
        AgentRunError::Build(AgentBuildError::Session(SessionRuntimeError::Validation(
            ValidationError::ApprovalRequired
        )))
    ));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[tokio::test]
async fn arun_agent_closes_after_a_successful_run() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("done"));
    let result = arun_agent(fixture.run("hi", settings())).await.unwrap();
    assert_eq!(result.text, "done");
    assert_eq!(
        fixture.recording.calls(),
        vec!["start".to_owned(), "turn".to_owned(), "stop".to_owned()]
    );
}

#[tokio::test]
async fn arun_agent_closes_after_a_failed_run() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("partial"));
    fixture.plan.push_failure(missing_runtime());
    let error = run_error(arun_agent(fixture.run("hi", settings())).await);
    assert!(matches!(
        error,
        AgentRunError::Session(SessionRuntimeError::Harness(HarnessError::InstallFailed(_)))
    ));
    assert_eq!(
        fixture.recording.calls(),
        vec!["start".to_owned(), "turn".to_owned(), "stop".to_owned()]
    );
}

#[tokio::test]
async fn arun_agent_leaves_the_session_open_when_start_failed() {
    let fixture = Fixture::default();
    fixture.recording.set_fail_start();
    let error = run_error(arun_agent(fixture.run("hi", settings())).await);
    assert!(matches!(
        error,
        AgentRunError::Session(SessionRuntimeError::Harness(
            HarnessError::TurnFailed { .. }
        ))
    ));
    assert_eq!(fixture.recording.calls(), vec!["start".to_owned()]);
}

#[tokio::test]
async fn arun_agent_returns_the_run_result_when_close_fails() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("done"));
    fixture.recording.set_fail_stop();
    let result = arun_agent(fixture.run("hi", settings())).await.unwrap();
    assert_eq!(result.text, "done");
    assert_eq!(
        fixture.recording.calls(),
        vec!["start".to_owned(), "turn".to_owned(), "stop".to_owned()]
    );
}
