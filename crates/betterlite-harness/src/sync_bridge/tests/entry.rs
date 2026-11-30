use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use crate::agent_api::error::AgentBuildError;
use crate::agent_api::run::arun_agent;
use crate::errors::HarnessError;
use crate::events::Event;
use crate::session::BuildError;
use crate::session::routing::RouteError;
use crate::session_runtime::error::SessionRuntimeError;
use crate::sync_bridge::entry::run::run_agent;
use crate::sync_bridge::entry::stream::stream_agent;
use crate::sync_bridge::entry::{AgentOutput, agent};
use crate::sync_bridge::error::SyncBridgeError;
use crate::types::JsonObject;

use super::support::{
    Fixture, Outcome, WAIT, drain, error_of, labels, settings, sync_runtime, text,
};

#[test]
fn stream_agent_closes_the_session_before_done_reaches_the_reader() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    let mut stream = stream_agent(&runtime, fixture.run("hi", settings())).unwrap();
    assert!(fixture.recording.calls().is_empty());
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    assert!(!fixture.recording.saw("stop"));
    let done = stream.next().unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(fixture.recording.saw("stop"));
    assert!(stream.result().is_some_and(|result| result.text == "a"));
    assert!(stream.next().is_none());
}

#[test]
fn stream_agent_holds_the_first_event_until_the_close_returns() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    let gate = fixture.recording.hold_stop();
    let mut stream = stream_agent(&runtime, fixture.run("hi", settings())).unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let item = stream.next().unwrap().unwrap();
            let done = matches!(item, Event::Done { .. });
            let _sent = sender.send((done, stream.result().is_some()));
        });
        fixture.recording.wait_for("stop");
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(_early) => panic!("the stream delivered an event while the close was still blocked"),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("the reader stopped before the close"),
        }
        gate.notify_one();
        let (done, has_result) = receiver.recv_timeout(WAIT).unwrap();
        assert!(done);
        assert!(has_result);
        reader.join().unwrap();
    });
}

#[test]
fn stream_agent_closes_when_the_reader_stops_early() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let mut stream = stream_agent(&runtime, fixture.run("hi", settings())).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    stream.close().unwrap();
    assert!(fixture.recording.saw("stop"));
    stream.close().unwrap();
}

#[test]
fn stream_agent_returns_validation_errors_before_any_event() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    let mut unroutable = settings();
    unroutable.model = Some("litellm_proxy/gpt-4o".to_owned());
    let error = error_of(stream_agent(&runtime, fixture.run("hi", unroutable)));
    assert!(matches!(
        error,
        SyncBridgeError::Build(AgentBuildError::Build(BuildError::Route(
            RouteError::MissingBase
        )))
    ));
    assert!(fixture.recording.calls().is_empty());
    assert_eq!(fixture.endpoints.opens(), 0);
}

#[test]
fn stream_agent_holds_a_trailing_error_until_after_the_close() {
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
    let mut stream = stream_agent(&runtime, fixture.run("hi", schema)).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    let done = stream.next().unwrap().unwrap();
    assert!(matches!(done, Event::Done { .. }));
    assert!(fixture.recording.saw("stop"));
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

#[test]
fn agent_returns_a_result_without_the_flag_and_a_stream_with_it() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("hello"));
    let outcome = agent(&runtime, fixture.run("hi", settings()), false).unwrap();
    let AgentOutput::Result(result) = outcome else {
        panic!("agent without the flag returned a stream");
    };
    assert_eq!(result.text, "hello");

    let streamed = Fixture::default();
    streamed.plan.push_event(text("hello"));
    let streamed_outcome = agent(&runtime, streamed.run("hi", settings()), true).unwrap();
    let AgentOutput::Stream(mut stream) = streamed_outcome else {
        panic!("agent with the flag returned a result");
    };
    assert_eq!(labels(&drain(&mut stream)), ["text:hello", "done"]);
    assert!(stream.result().is_some_and(|result| result.text == "hello"));
}

#[test]
fn run_agent_matches_the_async_path() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("hello"));
    let sync_result = run_agent(&runtime, fixture.run("hi", settings())).unwrap();

    let async_fixture = Fixture::default();
    async_fixture.plan.push_event(text("hello"));
    let local = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let async_result = local
        .block_on(arun_agent(async_fixture.run("hi", settings())))
        .unwrap();
    assert_eq!(sync_result.text, async_result.text);
    assert_eq!(sync_result.stop_reason, async_result.stop_reason);
    assert_eq!(sync_result.text, "hello");
}

#[test]
fn dropping_a_one_shot_stream_closes_the_session() {
    let runtime = sync_runtime();
    let fixture = Fixture::default();
    fixture.plan.push_event(text("a"));
    fixture.plan.set_pending();
    let mut stream = stream_agent(&runtime, fixture.run("hi", settings())).unwrap();
    let first = stream.next().unwrap().unwrap();
    assert!(matches!(first, Event::Text { .. }));
    drop(stream);
    fixture.recording.wait_for("stop");
}
