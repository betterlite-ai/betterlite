use std::time::Duration;

use crate::errors::HarnessError;
use crate::events::{Decision, Event};
use crate::session_runtime::error::SessionRuntimeError;
use crate::sync_bridge::entry::session::agent_session;
use crate::sync_bridge::error::SyncBridgeError;
use crate::types::{JsonObject, StopReason};

use super::support::{
    Fixture, Outcome, approval_event, drain, labels, run_until_ready, settings, sync_runtime, text,
};

#[test]
fn stream_yields_events_in_order_and_ends_with_done() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_turn(vec![text("a"), text("b")]);
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    assert!(stream.result().is_none());
    let items = drain(&mut stream);
    assert_eq!(labels(&items), ["text:a", "text:b", "done"]);
    assert!(stream.result().is_some_and(|result| result.text == "ab"));
    assert!(stream.next().is_none());
}

#[test]
fn a_slow_reader_never_lets_the_handler_run_ahead() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_turn(vec![text("a"), text("b")]);
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    assert!(fixture.recording.calls().is_empty());
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    assert_eq!(fixture.recording.count("yield:"), 1);
    fixture
        .recording
        .stays_at_most("yield:", 1, Duration::from_millis(50));
    let second = stream.next().unwrap().unwrap();
    assert!(matches!(second, Event::Text { .. }));
    assert_eq!(fixture.recording.count("yield:"), 2);
}

#[test]
fn cancel_before_the_first_next_ends_with_done_cancelled() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("never"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    stream.cancel();
    let items = drain(&mut stream);
    assert_eq!(labels(&items), ["done"]);
    assert!(
        stream
            .result()
            .is_some_and(|result| result.stop_reason == StopReason::Cancelled)
    );
    assert!(fixture.recording.saw("stop"));
}

#[test]
fn cancel_mid_turn_ends_with_done_cancelled() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    stream.cancel();
    let done = stream.next().unwrap().unwrap();
    assert!(matches!(&done, Event::Done { result } if result.stop_reason == StopReason::Cancelled));
    assert!(stream.next().is_none());
    assert!(
        stream
            .result()
            .is_some_and(|result| result.stop_reason == StopReason::Cancelled)
    );
}

#[test]
fn close_mid_turn_stops_the_turn_and_is_idempotent() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    stream.close().unwrap();
    assert!(fixture.recording.saw("turn-dropped"));
    assert!(session.results().unwrap().is_empty());
    stream.close().unwrap();
    let result = session.run("after".to_owned()).unwrap();
    assert_eq!(result.stop_reason, StopReason::Done);
    assert!(stream.next().is_none());
}

#[test]
fn an_approval_answered_between_next_calls_reaches_the_handler() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    let (approval, decision) = approval_event("write");
    fixture.plan.push_event(approval);
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    let first = stream.next().unwrap().unwrap();
    let Event::Approval(pending) = &first else {
        panic!("the first item was not an approval");
    };
    assert!(pending.decision.get().is_none());
    pending.decision.set(Decision::Allow).unwrap();
    let done = stream.next().unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(fixture.recording.saw("approval-seen:Some(Allow)"));
    assert!(matches!(decision.get(), Some(Decision::Allow)));
}

#[test]
fn dropping_a_stream_frees_the_turn() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    drop(stream);
    let result = run_until_ready(&session);
    assert_eq!(result.stop_reason, StopReason::Done);
}

#[test]
fn close_before_the_first_next_frees_the_session() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("never"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    stream.close().unwrap();
    assert!(fixture.recording.calls().is_empty());
    let result = session.run("after".to_owned()).unwrap();
    assert_eq!(result.text, "never");
}

#[test]
fn a_trailing_error_after_done_is_yielded_then_the_stream_ends() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.push_outcome(Outcome {
        final_text: None,
        output_json: Some("not json".to_owned()),
        usage: None,
        cost: None,
    });
    let mut schema = settings();
    schema.output_schema = Some(JsonObject::new());
    let session = agent_session(&runtime, fixture.session(schema)).unwrap();
    let mut stream = session.stream("hi".to_owned()).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    assert!(stream.result().is_none());
    let done = stream.next().unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(stream.result().is_some());
    let failed = stream.next().unwrap().unwrap_err();
    assert!(matches!(
        &failed,
        SyncBridgeError::Session(SessionRuntimeError::Harness(
            HarnessError::OutputInvalid { .. }
        ))
    ));
    assert!(stream.result().is_some());
    assert!(stream.next().is_none());
}
