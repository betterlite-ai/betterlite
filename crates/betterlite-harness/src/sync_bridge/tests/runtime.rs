use std::sync::Arc;
use std::thread;

use tokio::sync::Barrier;

use crate::agent_api::args::StateInput;
use crate::events::Event;
use crate::sync_bridge::entry::resume::agent_resume;
use crate::sync_bridge::entry::run::run_agent;
use crate::sync_bridge::entry::session::agent_session;
use crate::sync_bridge::entry::stream::stream_agent;
use crate::sync_bridge::error::SyncBridgeError;
use crate::types::Harness;

use super::support::{
    Fixture, error_of, harness_state, race_barrier, settings, sync_runtime, text,
};

#[test]
fn two_calls_share_one_named_loop_thread() {
    let runtime = sync_runtime();
    let barrier = Arc::new(Barrier::new(2));
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| runtime.run("agent", race_barrier(Arc::clone(&barrier))));
        let second = scope.spawn(|| runtime.run("agent", race_barrier(Arc::clone(&barrier))));
        (first.join().unwrap(), second.join().unwrap())
    });
    let (first_id, first_name) = first.unwrap().unwrap();
    let (second_id, second_name) = second.unwrap().unwrap();
    assert_eq!(first_name, "litellm-harness-loop");
    assert_eq!(second_name, first_name);
    assert_eq!(first_id, second_id);
}

fn assert_in_loop(error: &SyncBridgeError, name: &str) {
    let SyncBridgeError::InRunningLoop { name: recorded } = error else {
        panic!("expected InRunningLoop, got {error:?}");
    };
    assert_eq!(*recorded, name);
    assert_eq!(
        error.to_string(),
        format!(
            "litellm.{name}() cannot be called from a running event loop; use `await litellm.a{name}(...)` instead"
        )
    );
}

#[test]
fn entry_calls_inside_a_runtime_return_the_in_loop_error() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    let state = StateInput::from(harness_state(
        Harness::DeepAgents,
        Some("native-123"),
        Some("gpt-4o"),
    ));
    let local = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (run_error, stream_error, session_error, resume_error) = local.block_on(async {
        let run_error = error_of(run_agent(&runtime, fixture.run("hi", settings())));
        let stream_error = error_of(stream_agent(&runtime, fixture.run("hi", settings())));
        let session_error = error_of(agent_session(&runtime, fixture.session(settings())));
        let resume_error = error_of(agent_resume(&runtime, fixture.resume(state, settings())));
        (run_error, stream_error, session_error, resume_error)
    });
    assert_in_loop(&run_error, "agent");
    assert_in_loop(&stream_error, "agent");
    assert_in_loop(&session_error, "agent_session");
    assert_in_loop(&resume_error, "agent_resume");
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[test]
fn stream_and_session_calls_inside_a_runtime_return_the_in_loop_error() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    let session = agent_session(&runtime, fixture.session(settings())).unwrap();
    let mut stream = session.stream("one".to_owned()).unwrap();
    assert!(fixture.recording.calls().is_empty());
    let local = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (stream_error, run_error) = local.block_on(async {
        let stream_error = match stream.next() {
            Some(Err(error)) => error,
            Some(Ok(_event)) => panic!("the stream read an event inside a runtime"),
            None => panic!("the stream ended inside a runtime"),
        };
        let run_error = error_of(session.run("two".to_owned()));
        (stream_error, run_error)
    });
    assert_in_loop(&stream_error, "stream");
    assert_in_loop(&run_error, "run");
    assert!(fixture.recording.calls().is_empty());
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    let done = stream.next().unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(stream.next().is_none());
    let result = session.run("two".to_owned()).unwrap();
    assert!(result.text.is_empty());
}

#[test]
fn a_panicked_future_returns_loop_lost_and_the_runtime_keeps_serving() {
    let runtime = sync_runtime();
    let error = error_of(runtime.run("agent", async {
        panic!("the scripted future panicked");
    }));
    assert!(matches!(error, SyncBridgeError::LoopLost));
    let value = runtime.run("agent", async { 7_u32 }).unwrap();
    assert_eq!(value, 7);
}
