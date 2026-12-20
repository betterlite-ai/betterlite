use futures_util::StreamExt as _;
use rstest::rstest;

use crate::agent_api::error::{AgentBuildError, AgentRunError};
use crate::agent_api::session::{aagent_session, agent_capabilities};
use crate::agent_api::stream::{AgentOutcome, StreamSession as _, aagent, astream_agent};
use crate::errors::HarnessError;
use crate::events::{Approval, Decision, Event};
use crate::session::BuildError;
use crate::session::routing::RouteError;
use crate::session_runtime::error::SessionRuntimeError;
use crate::types::{Capability, Harness, JsonObject, PermissionMode, StopReason};

use super::support::{
    Fixture, Outcome, approval, build_error, drain, labels, missing_runtime, run_error, settings,
    text, tool_call,
};

#[tokio::test]
async fn stream_yields_the_handler_events_in_order() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.push_event(tool_call("read"));
    fixture.plan.push_event(text("b"));
    let mut session = aagent_session(fixture.session(settings())).unwrap();
    let mut stream = session.astream("hi".to_owned());
    assert!(stream.result().is_none());
    let items = drain(&mut stream).await;
    assert_eq!(labels(&items), ["text:a", "tool:read", "text:b", "done"]);
    assert!(matches!(stream.result(), Some(result) if result.text == "ab"));
}

#[tokio::test]
async fn stream_sets_the_result_once_done_passed() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    let mut session = aagent_session(fixture.session(settings())).unwrap();
    let mut stream = session.astream("hi".to_owned());
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    assert!(stream.result().is_none());
    let last = stream.next().await.unwrap().unwrap();
    assert!(matches!(last, Event::Done { .. }));
    assert!(stream.result().is_some());
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn stream_cancel_ends_with_done_cancelled() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let mut session = aagent_session(fixture.session(settings())).unwrap();
    let mut stream = session.astream("hi".to_owned());
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    stream.cancel();
    let done = stream.next().await.unwrap().unwrap();
    assert!(matches!(&done, Event::Done { result } if result.stop_reason == StopReason::Cancelled));
    assert!(stream.next().await.is_none());
    assert!(
        stream
            .result()
            .is_some_and(|result| result.stop_reason == StopReason::Cancelled)
    );
}

// the consumer answers the approval the stream just delivered, before asking for the next event
fn allow_the_approval(item: Result<Event, SessionRuntimeError>) -> Approval {
    let Ok(Event::Approval(pending)) = item else {
        panic!("the first item was not an approval");
    };
    assert!(pending.decision.get().is_none());
    pending.decision.set(Decision::Allow).unwrap();
    pending
}

#[tokio::test]
async fn streams_deliver_approvals_to_the_consumer() {
    let fixture = Fixture::default();
    fixture.plan.push_event(approval("write"));
    let mut session = aagent_session(fixture.session(settings())).unwrap();
    let mut session_stream = session.astream("hi".to_owned());
    let session_answer = allow_the_approval(session_stream.next().await.unwrap());
    assert!(matches!(
        session_stream.next().await.unwrap().unwrap(),
        Event::Done { .. }
    ));
    assert!(matches!(
        session_answer.decision.get(),
        Some(Decision::Allow)
    ));

    let owned = Fixture::default();
    owned.plan.push_event(approval("write"));
    let mut owned_stream = astream_agent(owned.run("hi", settings())).unwrap();
    let owned_answer = allow_the_approval(owned_stream.next().await.unwrap());
    assert!(matches!(
        owned_stream.next().await.unwrap().unwrap(),
        Event::Done { .. }
    ));
    assert!(matches!(owned_answer.decision.get(), Some(Decision::Allow)));
    assert!(owned.recording.calls().contains(&"stop".to_owned()));
}

#[test]
fn astream_agent_returns_a_build_error_before_any_event() {
    let fixture = Fixture::default();
    let mut unroutable = settings();
    unroutable.model = Some("litellm_proxy/gpt-4o".to_owned());
    let error = build_error(astream_agent(fixture.run("hi", unroutable)));
    assert!(matches!(
        error,
        AgentBuildError::Build(BuildError::Route(RouteError::MissingBase))
    ));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[tokio::test]
async fn astream_agent_closes_before_done_reaches_the_reader() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    let mut stream = astream_agent(fixture.run("hi", settings())).unwrap();
    assert!(fixture.recording.calls().is_empty());
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    assert_eq!(
        fixture.recording.calls(),
        vec!["start".to_owned(), "turn".to_owned()]
    );
    let done = stream.next().await.unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
    assert!(stream.result().is_some_and(|result| result.text == "a"));
}

#[tokio::test]
async fn astream_agent_holds_the_output_error_until_after_the_close() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_outcome(Outcome {
        final_text: None,
        output_json: Some("not json".to_owned()),
    });
    let mut schema = settings();
    schema.output_schema = Some(JsonObject::new());
    let mut stream = astream_agent(fixture.run("hi", schema)).unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    let done = stream.next().await.unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
    let failed = stream.next().await.unwrap();
    assert!(matches!(
        &failed,
        Err(SessionRuntimeError::Harness(
            HarnessError::OutputInvalid { .. }
        ))
    ));
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn astream_agent_closes_when_the_turn_fails() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.push_failure(missing_runtime());
    let mut stream = astream_agent(fixture.run("hi", settings())).unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    let failed = stream.next().await.unwrap();
    assert!(matches!(
        &failed,
        Err(SessionRuntimeError::Harness(HarnessError::InstallFailed(_)))
    ));
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
    assert!(stream.next().await.is_none());
}

#[tokio::test]
async fn astream_agent_yields_a_start_failure_as_the_first_error() {
    let fixture = Fixture::default();
    fixture.recording.set_fail_start();
    let mut stream = astream_agent(fixture.run("hi", settings())).unwrap();
    let failed = stream.next().await.unwrap();
    assert!(matches!(
        &failed,
        Err(SessionRuntimeError::Harness(
            HarnessError::TurnFailed { .. }
        ))
    ));
    assert_eq!(fixture.recording.calls(), vec!["start".to_owned()]);
    assert!(stream.next().await.is_none());
    assert!(stream.result().is_none());
}

#[tokio::test]
async fn astream_agent_does_not_surface_a_close_failure() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.recording.set_fail_stop();
    let mut stream = astream_agent(fixture.run("hi", settings())).unwrap();
    let items = drain(&mut stream).await;
    assert_eq!(labels(&items), ["text:a", "done"]);
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn aclose_closes_the_owned_session() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let mut stream = astream_agent(fixture.run("hi", settings())).unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    stream.aclose().await;
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn aclose_completes_the_cancelled_turn_on_the_session() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let mut session = aagent_session(fixture.session(settings())).unwrap();
    let mut stream = session.astream("hi".to_owned());
    let first = stream.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    stream.aclose().await;
    assert_eq!(session.results.len(), 1);
    assert_eq!(session.results[0].stop_reason, StopReason::Cancelled);
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn aclose_before_the_first_poll_closes_the_session() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("never"));
    let stream = astream_agent(fixture.run("hi", settings())).unwrap();
    stream.aclose().await;
    assert!(fixture.recording.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn dropping_the_stream_leaves_the_session_open() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let mut owned = astream_agent(fixture.run("hi", settings())).unwrap();
    let first = owned.next().await.unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    drop(owned);
    assert!(!fixture.recording.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn aagent_without_the_flag_returns_a_result() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("hello"));
    let outcome = aagent(fixture.run("hi", settings()), false).await.unwrap();
    let AgentOutcome::Result(result) = outcome else {
        panic!("aagent(false) returned a stream");
    };
    assert_eq!(result.text, "hello");
    assert_eq!(
        fixture.recording.calls(),
        vec!["start".to_owned(), "turn".to_owned(), "stop".to_owned()]
    );
}

#[tokio::test]
async fn aagent_with_the_flag_returns_a_stream() {
    let fixture = Fixture::default();
    fixture.plan.push_event(text("hello"));
    let outcome = aagent(fixture.run("hi", settings()), true).await.unwrap();
    let AgentOutcome::Stream(mut stream) = outcome else {
        panic!("aagent(true) returned a result");
    };
    let items = drain(&mut stream).await;
    assert_eq!(labels(&items), ["text:hello", "done"]);
    assert!(stream.result().is_some_and(|result| result.text == "hello"));
}

#[rstest]
#[case::result(false)]
#[case::stream(true)]
#[tokio::test]
async fn aagent_reports_a_build_error_when_awaited(#[case] stream: bool) {
    let fixture = Fixture::default();
    let mut unroutable = settings();
    unroutable.model = Some("litellm_proxy/gpt-4o".to_owned());
    let error = run_error(aagent(fixture.run("hi", unroutable), stream).await);
    assert!(matches!(
        error,
        AgentRunError::Build(AgentBuildError::Build(BuildError::Route(
            RouteError::MissingBase
        )))
    ));
    assert!(fixture.recording.calls().is_empty());
}

#[rstest]
#[case::claude_code(
    Harness::ClaudeCode,
    &[
        Capability::StructuredOutput,
        Capability::ToolFiltering,
        Capability::Skills,
        Capability::Resume
    ],
    &[
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::Full
    ]
)]
#[case::codex(
    Harness::Codex,
    &[
        Capability::StructuredOutput,
        Capability::Skills,
        Capability::Resume
    ],
    &[PermissionMode::ReadOnly, PermissionMode::Full]
)]
#[case::opencode(
    Harness::OpenCode,
    &[
        Capability::StructuredOutput,
        Capability::ToolFiltering,
        Capability::Skills,
        Capability::Resume
    ],
    &[
        PermissionMode::ReadOnly,
        PermissionMode::Edit,
        PermissionMode::Full
    ]
)]
#[case::deepagents(
    Harness::DeepAgents,
    &[
        Capability::StructuredOutput,
        Capability::ToolApproval,
        Capability::ToolFiltering,
        Capability::History,
        Capability::CustomTools,
        Capability::Skills,
        Capability::Resume
    ],
    &[
        PermissionMode::ReadOnly,
        PermissionMode::Ask,
        PermissionMode::Edit,
        PermissionMode::Full
    ]
)]
#[test]
fn agent_capabilities_match_each_harness(
    #[case] harness: Harness,
    #[case] supported: &'static [Capability],
    #[case] permissions: &'static [PermissionMode],
) {
    let capabilities = agent_capabilities(harness);
    assert_eq!(capabilities.supported, supported.iter().copied().collect());
    assert_eq!(
        capabilities.permission_modes,
        permissions.iter().copied().collect()
    );
}
