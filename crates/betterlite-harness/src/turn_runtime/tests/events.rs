use std::time::Duration;

use futures_util::StreamExt as _;
use rust_decimal::Decimal;
use tokio::time::timeout;

use crate::errors::HarnessError;
use crate::events::{Event, RunResult};
use crate::session_runtime::error::SessionRuntimeError;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;
use crate::types::{StopReason, Usage};

use super::support::{
    Item, Outcome, Plan, ScriptedSandbox, build, done_result, drain, settings, text, tool_call,
};

#[tokio::test]
async fn events_a_turn_yields_the_handler_events_in_order_then_done() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("a")));
    plan.push(Item::Event(tool_call("read")));
    plan.push(Item::Event(text("b")));
    let mut session = build(&sandbox, &plan, &settings());
    let session_id = session.ctx.session_id.clone();
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 4);
    assert!(matches!(&items[0], Ok(Event::Text { delta }) if delta == "a"));
    assert!(matches!(&items[1], Ok(Event::ToolCall { name, .. }) if name == "read"));
    assert!(matches!(&items[2], Ok(Event::Text { delta }) if delta == "b"));
    let result = done_result(&items);
    assert_eq!(result.text, "ab");
    assert_eq!(result.events.len(), 3);
    assert_eq!(result.stop_reason, StopReason::Done);
    assert_eq!(result.session_id, session_id);
    assert!(result.files.is_empty());
    assert_eq!(result.usage, Usage::default());
    assert_eq!(result.cost, Decimal::ZERO);
    assert_eq!(session.results.len(), 1);
}

#[tokio::test]
async fn events_a_done_from_the_handler_is_dropped_and_not_recorded() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("a")));
    plan.push(Item::Event(Event::Done {
        result: RunResult {
            text: "from the handler".to_owned(),
            output: None,
            files: Vec::new(),
            events: Vec::new(),
            usage: Usage::default(),
            cost: Decimal::ZERO,
            stop_reason: StopReason::Done,
            session_id: "handler".to_owned(),
        },
    }));
    plan.push(Item::Event(text("b")));
    let mut session = build(&sandbox, &plan, &settings());
    let session_id = session.ctx.session_id.clone();
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 3);
    assert!(matches!(&items[0], Ok(Event::Text { delta }) if delta == "a"));
    assert!(matches!(&items[1], Ok(Event::Text { delta }) if delta == "b"));
    let result = done_result(&items);
    assert_eq!(result.text, "ab");
    assert_eq!(result.events.len(), 2);
    assert_eq!(result.session_id, session_id);
}

#[tokio::test]
async fn events_a_running_turn_rejects_a_second_one_before_touching_the_sandbox() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let mut session = build(&sandbox, &plan, &settings());
    let permit = session.begin_turn().unwrap();
    let rejected =
        drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(rejected.len(), 1);
    assert!(matches!(
        rejected.first(),
        Some(Err(SessionRuntimeError::TurnRunning))
    ));
    assert_eq!(sandbox.snapshots(), 0);
    drop(permit);
    plan.push(Item::Event(text("next")));
    let items = drain(session.turn_events("again".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(done_result(&items).text, "next");
}

#[tokio::test]
async fn events_a_closed_session_fails_before_any_snapshot() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let mut session = build(&sandbox, &plan, &settings());
    session.close().await;
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 1);
    assert!(matches!(
        items.first(),
        Some(Err(SessionRuntimeError::Harness(
            HarnessError::SessionClosed
        )))
    ));
    assert_eq!(sandbox.snapshots(), 0);
    assert!(session.results.is_empty());
}

#[tokio::test]
async fn events_a_snapshot_error_ends_the_turn_without_done_and_frees_the_session() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    sandbox.set_fail_snapshot(true);
    let mut session = build(&sandbox, &plan, &settings());
    let failed =
        drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(failed.len(), 1);
    assert!(matches!(
        failed.first(),
        Some(Err(SessionRuntimeError::Harness(
            HarnessError::Sandbox { .. }
        )))
    ));
    assert!(session.results.is_empty());
    sandbox.set_fail_snapshot(false);
    plan.push(Item::Event(text("ok")));
    let items = drain(session.turn_events("again".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(done_result(&items).text, "ok");
    assert_eq!(session.results.len(), 1);
}

#[tokio::test]
async fn events_dropping_the_stream_frees_the_session_without_a_result() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let mut session = build(&sandbox, &plan, &settings());
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let polled = timeout(Duration::ZERO, stream.next()).await;
    polled.unwrap_err();
    drop(stream);
    assert_eq!(plan.dropped(), 1);
    assert_eq!(plan.calls(), vec!["start".to_owned()]);
    assert!(session.results.is_empty());
    plan.set_pending(false);
    plan.push(Item::Event(text("next")));
    let items = drain(session.turn_events("again".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(done_result(&items).text, "next");
}

#[tokio::test]
async fn events_each_turn_starts_from_a_clean_outcome() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(Outcome {
        final_text: Some("first".to_owned()),
        output_json: None,
        usage: None,
        cost: None,
    });
    plan.push(Item::Event(text("first")));
    let mut session = build(&sandbox, &plan, &settings());
    let first = drain(session.turn_events("one".to_owned(), TurnControl::default(), false)).await;
    plan.set_outcome(Outcome::default());
    plan.push(Item::Event(text("second")));
    let second = drain(session.turn_events("two".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(done_result(&first).text, "first");
    assert_eq!(done_result(&second).text, "second");
    assert_eq!(done_result(&second).events.len(), 1);
    assert_eq!(session.results.len(), 2);
    assert_eq!(plan.calls(), vec!["start".to_owned()]);
}
