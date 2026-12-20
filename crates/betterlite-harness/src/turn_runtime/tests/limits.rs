use std::time::Duration;

use futures_util::StreamExt as _;
use rstest::rstest;
use tokio::time::{advance, timeout};

use crate::errors::HarnessError;
use crate::events::Event;
use crate::session_runtime::error::SessionRuntimeError;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;
use crate::types::{JsonObject, StopReason};

use super::support::{
    Item, Plan, ScriptError, ScriptedSandbox, build, done_result, drain, settings, text, tool_call,
};

#[rstest]
#[case::below_the_limit(2, 1, 1, StopReason::Done)]
#[case::at_the_limit(1, 1, 1, StopReason::Done)]
#[case::one_above(1, 2, 1, StopReason::MaxTurns)]
#[case::far_above(2, 4, 2, StopReason::MaxTurns)]
#[tokio::test]
async fn limits_max_turns_is_a_strict_bound(
    #[case] max_turns: u32,
    #[case] calls: usize,
    #[case] recorded: usize,
    #[case] expected: StopReason,
) {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    (0..calls).for_each(|index| plan.push(Item::Event(tool_call(&format!("call{index}")))));
    let mut tuning = settings();
    tuning.max_turns = Some(max_turns);
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    assert_eq!(result.stop_reason, expected);
    assert_eq!(result.events.len(), recorded);
    let stopped = plan.calls().contains(&"stop".to_owned());
    assert_eq!(stopped, expected != StopReason::Done);
}

#[tokio::test]
async fn limits_a_builtin_tool_call_counts_toward_the_limit() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(Event::ToolCall {
        id: "builtin-1".to_owned(),
        name: "grep".to_owned(),
        native_name: "grep".to_owned(),
        input: JsonObject::new(),
        builtin: true,
    }));
    plan.push(Item::Event(tool_call("read")));
    let mut tuning = settings();
    tuning.max_turns = Some(1);
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::MaxTurns);
    assert_eq!(result.events.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn limits_a_timeout_ends_the_turn_and_drops_the_handler_stream() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("a")));
    plan.push(Item::Event(text("b")));
    let mut tuning = settings();
    tuning.timeout = Some(Duration::from_secs(5));
    let mut session = build(&sandbox, &plan, &tuning);
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let first = stream.next().await.unwrap();
    assert!(matches!(first, Ok(Event::Text { .. })));
    advance(Duration::from_secs(6)).await;
    let rest = stream.collect::<Vec<_>>().await;
    let result = done_result(&rest);
    assert_eq!(result.stop_reason, StopReason::Timeout);
    assert_eq!(result.text, "a");
    assert!(!plan.completed());
    assert_eq!(plan.dropped(), 1);
    assert!(plan.calls().contains(&"stop".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn limits_a_wait_that_passes_the_deadline_times_out() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let mut tuning = settings();
    tuning.timeout = Some(Duration::from_secs(5));
    let mut session = build(&sandbox, &plan, &tuning);
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let polled = timeout(Duration::ZERO, stream.next()).await;
    polled.unwrap_err();
    advance(Duration::from_secs(6)).await;
    let rest = stream.collect::<Vec<_>>().await;
    let result = done_result(&rest);
    assert_eq!(result.stop_reason, StopReason::Timeout);
    assert!(!plan.completed());
    assert_eq!(plan.dropped(), 1);
    assert!(plan.calls().contains(&"stop".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn limits_a_cancel_wins_over_a_timeout() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let mut tuning = settings();
    tuning.timeout = Some(Duration::from_secs(5));
    let mut session = build(&sandbox, &plan, &tuning);
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control.clone(), false));
    let polled = timeout(Duration::ZERO, stream.next()).await;
    polled.unwrap_err();
    advance(Duration::from_secs(6)).await;
    control.cancel();
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(done_result(&rest).stop_reason, StopReason::Cancelled);
}

#[tokio::test]
async fn limits_a_cancel_wins_over_max_turns() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let control = TurnControl::default();
    plan.set_control(&control);
    plan.push(Item::Event(tool_call("first")));
    plan.push(Item::CancelThen(tool_call("cross")));
    let mut tuning = settings();
    tuning.max_turns = Some(1);
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), control, false)).await;
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.events.len(), 1);
}

#[tokio::test]
async fn limits_a_cancel_before_the_turn_starts_ends_cancelled() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("never")));
    let mut session = build(&sandbox, &plan, &settings());
    let control = TurnControl::default();
    control.cancel();
    let items = drain(session.turn_events("hello".to_owned(), control, false)).await;
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.text, "");
    assert!(result.events.is_empty());
    assert!(plan.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn limits_a_cancel_that_lands_as_the_stream_ends_is_not_lost() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let control = TurnControl::default();
    plan.set_control(&control);
    plan.push(Item::CancelThenEnd);
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), control, false)).await;
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.text, "");
    assert!(result.events.is_empty());
}

#[tokio::test]
async fn limits_a_cancel_mid_turn_keeps_the_events_already_yielded() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    plan.push(Item::Event(text("a")));
    plan.push(Item::Event(text("b")));
    let mut session = build(&sandbox, &plan, &settings());
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control.clone(), false));
    let first = stream.next().await.unwrap();
    assert!(matches!(first, Ok(Event::Text { .. })));
    control.cancel();
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(rest.len(), 1);
    let result = done_result(&rest);
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.text, "a");
}

#[tokio::test]
async fn limits_a_handler_error_becomes_a_runtime_error_result() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("a")));
    plan.push(Item::Error(ScriptError::TurnFailed));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 2);
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::RuntimeError);
    assert_eq!(
        result.text,
        "a\n\nHarnessError: the runtime reported a failed turn: the scripted turn failed"
    );
    assert_eq!(session.results.len(), 1);
    assert!(plan.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn limits_a_handler_error_without_text_is_the_whole_text() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Error(ScriptError::TurnFailed));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::RuntimeError);
    assert_eq!(
        result.text,
        "HarnessError: the runtime reported a failed turn: the scripted turn failed"
    );
}

#[tokio::test]
async fn limits_a_stream_error_wins_over_a_cancel() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let control = TurnControl::default();
    plan.set_control(&control);
    plan.push(Item::CancelThenError(ScriptError::TurnFailed));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), control, false)).await;
    assert_eq!(done_result(&items).stop_reason, StopReason::RuntimeError);
}

#[tokio::test]
async fn limits_an_install_failure_ends_the_stream_without_done() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Error(ScriptError::InstallFailed));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 1);
    assert!(matches!(
        items.first(),
        Some(Err(SessionRuntimeError::Harness(
            HarnessError::InstallFailed(_)
        )))
    ));
    assert!(session.results.is_empty());
    assert_eq!(sandbox.snapshots(), 1);
    assert!(!plan.calls().contains(&"stop".to_owned()));
}

#[tokio::test]
async fn limits_an_unsupported_capability_ends_the_stream_without_done() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Error(ScriptError::CapabilityUnsupported));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 1);
    assert!(matches!(
        items.first(),
        Some(Err(SessionRuntimeError::Harness(
            HarnessError::CapabilityUnsupported { .. }
        )))
    ));
    assert!(session.results.is_empty());
    assert_eq!(sandbox.snapshots(), 1);
    assert!(!plan.calls().contains(&"stop".to_owned()));
}
