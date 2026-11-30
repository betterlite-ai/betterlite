use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::StreamExt as _;

use crate::events::{Decision, Event};
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;
use crate::types::StopReason;

use super::support::{
    Item, Plan, ScriptedSandbox, approval_event, build, callback, done_result, drain, drive_until,
    next_item, panicking_callback, pending_callback, settings, text,
};

#[tokio::test]
async fn approval_a_callback_answer_allows_the_tool() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    let mut tuning = settings();
    tuning.on_approval = Some(callback(true));
    let mut session = build(&sandbox, &plan, &tuning);
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control.clone(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Approval(_)));
    drive_until(&mut stream, || decision.initialized()).await;
    assert_eq!(decision.get(), Some(&Decision::Allow));
    control.cancel();
    let rest = stream.collect::<Vec<_>>().await;
    let result = done_result(&rest);
    assert_eq!(result.stop_reason, StopReason::Cancelled);
    assert_eq!(result.events.len(), 1);
}

#[tokio::test]
async fn approval_a_callback_answer_denies_the_tool() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    let mut tuning = settings();
    tuning.on_approval = Some(callback(false));
    let mut session = build(&sandbox, &plan, &tuning);
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control.clone(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Approval(_)));
    drive_until(&mut stream, || decision.initialized()).await;
    assert_eq!(
        decision.get(),
        Some(&Decision::Deny {
            reason: "denied by on_approval".to_owned(),
        })
    );
    control.cancel();
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(done_result(&rest).stop_reason, StopReason::Cancelled);
}

#[tokio::test]
async fn approval_a_panicking_callback_denies_with_its_error() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    let mut tuning = settings();
    tuning.on_approval = Some(panicking_callback());
    let mut session = build(&sandbox, &plan, &tuning);
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control.clone(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Approval(_)));
    drive_until(&mut stream, || decision.initialized()).await;
    match decision.get() {
        Some(Decision::Deny { reason }) => {
            assert!(
                reason.starts_with("on_approval raised: "),
                "unexpected reason: {reason}"
            );
        }
        other => panic!("the approval was not denied: {other:?}"),
    }
    control.cancel();
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(done_result(&rest).stop_reason, StopReason::Cancelled);
}

#[tokio::test]
async fn approval_with_no_callback_a_non_interactive_turn_is_denied_at_arrival() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 2);
    assert_eq!(
        decision.get(),
        Some(&Decision::Deny {
            reason: "no approval handler".to_owned(),
        })
    );
    assert_eq!(done_result(&items).stop_reason, StopReason::Done);
}

#[tokio::test]
async fn approval_with_no_callback_an_interactive_turn_is_denied_after_the_consumer_moves_on() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    plan.push(Item::Event(text("after")));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), true)).await;
    assert_eq!(items.len(), 3);
    assert_eq!(
        decision.get(),
        Some(&Decision::Deny {
            reason: "approval not answered".to_owned(),
        })
    );
    assert_eq!(done_result(&items).stop_reason, StopReason::Done);
}

#[tokio::test]
async fn approval_a_consumer_answer_is_kept() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    let mut session = build(&sandbox, &plan, &settings());
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control, true));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Approval(_)));
    decision.set(Decision::Allow).unwrap();
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(done_result(&rest).stop_reason, StopReason::Done);
    assert_eq!(decision.get(), Some(&Decision::Allow));
}

#[tokio::test]
async fn approval_a_running_callback_is_aborted_when_the_turn_ends() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_pending(true);
    let (event, decision) = approval_event("bash");
    plan.push(Item::Event(event));
    let started = Arc::new(AtomicUsize::new(0));
    let aborted = Arc::new(AtomicUsize::new(0));
    let mut tuning = settings();
    tuning.on_approval = Some(pending_callback(&started, &aborted));
    let mut session = build(&sandbox, &plan, &tuning);
    let control = TurnControl::default();
    let mut stream = Box::pin(session.turn_events("hello".to_owned(), control.clone(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Approval(_)));
    drive_until(&mut stream, || started.load(Ordering::SeqCst) == 1).await;
    assert!(!decision.initialized());
    control.cancel();
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(done_result(&rest).stop_reason, StopReason::Cancelled);
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert_eq!(aborted.load(Ordering::SeqCst), 1);
    assert!(!decision.initialized());
}
