use rust_decimal::Decimal;

use crate::agent_api::args::StateInput;
use crate::agent_api::error::AgentRunError;
use crate::errors::HarnessError;
use crate::events::Event;
use crate::session_runtime::error::SessionRuntimeError;
use crate::sync_bridge::entry::resume::agent_resume;
use crate::sync_bridge::entry::session::agent_session;
use crate::sync_bridge::error::SyncBridgeError;
use crate::types::{JsonObject, StopReason, Usage};

use super::support::{Fixture, Outcome, drain, error_of, labels, settings, sync_runtime, text};

fn two_turns(fixture: &Fixture) {
    fixture.plan.push_turn(vec![text("a")]);
    fixture.plan.push_outcome(Outcome {
        final_text: None,
        output_json: None,
        usage: Some(Usage {
            input_tokens: 1,
            output_tokens: 2,
            calls: 1,
        }),
        cost: Some(Decimal::new(2, 0)),
    });
    fixture.plan.push_turn(vec![text("b")]);
    fixture.plan.push_outcome(Outcome {
        final_text: None,
        output_json: None,
        usage: Some(Usage {
            input_tokens: 3,
            output_tokens: 4,
            calls: 1,
        }),
        cost: Some(Decimal::new(5, 0)),
    });
}

#[test]
fn several_turns_share_the_session_id_and_sum_cost_and_usage() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    two_turns(&fixture);
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    session.start().unwrap();
    let first = session.run("one".to_owned()).unwrap();
    let second = session.run("two".to_owned()).unwrap();
    assert_eq!(first.text, "a");
    assert_eq!(second.text, "b");
    assert_eq!(first.session_id, session.session_id());
    assert_eq!(second.session_id, session.session_id());
    assert_eq!(session.cost().unwrap(), Decimal::new(5, 0));
    assert_eq!(
        session.usage().unwrap(),
        Usage {
            input_tokens: 3,
            output_tokens: 4,
            calls: 1,
        }
    );
    assert_eq!(session.results().unwrap().len(), 2);
}

#[test]
fn each_turn_records_the_usage_it_added() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    two_turns(&fixture);
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let first = session.run("one".to_owned()).unwrap();
    let second = session.run("two".to_owned()).unwrap();
    assert_eq!(
        first.usage,
        Usage {
            input_tokens: 1,
            output_tokens: 2,
            calls: 1,
        }
    );
    assert_eq!(
        second.usage,
        Usage {
            input_tokens: 2,
            output_tokens: 2,
            calls: 0,
        }
    );
}

#[test]
fn history_returns_the_handlers_messages() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    let message: JsonObject = serde_json::from_str(r#"{"role":"user","content":"hi"}"#).unwrap();
    fixture.recording.set_history(vec![message.clone()]);
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    assert_eq!(session.history().unwrap(), vec![message]);
}

#[test]
fn detach_gives_a_state_that_resumes() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.recording.set_native(Some("native-123"));
    fixture.plan.push_event(text("a"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    session.run("one".to_owned()).unwrap();
    let state = session.detach().unwrap();
    assert_eq!(state.native_session_id.as_deref(), Some("native-123"));
    let resumed = agent_resume(
        &runtime,
        fixture.resume(StateInput::from(state), settings()),
    )
    .unwrap();
    let result = resumed.run("three".to_owned()).unwrap();
    assert_eq!(result.stop_reason, StopReason::Done);
    assert!(fixture.recording.saw("resume:native-123"));
}

#[test]
fn a_resume_accepts_the_serialized_state_bytes() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.recording.set_native(Some("native-123"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    session.run("one".to_owned()).unwrap();
    let bytes = session.detach().unwrap().dumps().unwrap();
    let resumed = agent_resume(
        &runtime,
        fixture.resume(StateInput::from(bytes), settings()),
    )
    .unwrap();
    let result = resumed.run("three".to_owned()).unwrap();
    assert_eq!(result.stop_reason, StopReason::Done);
    assert!(fixture.recording.saw("resume:native-123"));
}

#[test]
fn stop_returns_the_final_state() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.recording.set_native(Some("native-123"));
    fixture.plan.push_event(text("a"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    session.run("one".to_owned()).unwrap();
    let state = session.stop().unwrap();
    assert_eq!(state.native_session_id.as_deref(), Some("native-123"));
}

fn assert_turn_running<T>(result: Result<T, SyncBridgeError>) {
    let error = error_of(result);
    assert!(matches!(error, SyncBridgeError::TurnRunning));
}

#[test]
fn calls_while_a_stream_owns_the_session_return_turn_running() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("one".to_owned()).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    assert_turn_running(session.run("x".to_owned()));
    assert_turn_running(session.start());
    assert_turn_running(session.close());
    assert_turn_running(session.cost());
    assert_turn_running(session.usage());
    assert_turn_running(session.results());
    assert_turn_running(session.detach());
    assert_turn_running(session.stop());
    assert_turn_running(session.history());
    stream.close().unwrap();
    let result = session.run("after".to_owned()).unwrap();
    assert_eq!(result.stop_reason, StopReason::Done);
}

#[test]
fn calls_work_after_the_stream_ended() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("one".to_owned()).unwrap();
    assert_eq!(labels(&drain(&mut stream)), ["text:a", "done"]);
    assert!(stream.next().is_none());
    let result = session.run("two".to_owned()).unwrap();
    assert_eq!(result.stop_reason, StopReason::Done);
}

#[test]
fn start_and_close_are_idempotent() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    session.start().unwrap();
    session.start().unwrap();
    assert_eq!(fixture.recording.count("start"), 1);
    session.close().unwrap();
    session.close().unwrap();
    assert_eq!(fixture.recording.count("stop"), 1);
    let failed = error_of(session.run("after".to_owned()));
    assert!(matches!(
        &failed,
        SyncBridgeError::Run(AgentRunError::Session(SessionRuntimeError::Harness(
            HarnessError::SessionClosed
        )))
    ));
}
