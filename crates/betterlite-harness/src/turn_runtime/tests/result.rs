use rust_decimal::Decimal;

use crate::errors::HarnessError;
use crate::events::Event;
use crate::session_runtime::error::SessionRuntimeError;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;
use crate::types::{JsonObject, StopReason, Usage};

use super::support::{
    Item, Outcome, Plan, ScriptedSandbox, build, done_result, drain, settings, text, tool_call,
};

fn outcome(final_text: Option<&str>, output_json: Option<&str>) -> Outcome {
    Outcome {
        final_text: final_text.map(str::to_owned),
        output_json: output_json.map(str::to_owned),
        usage: None,
        cost: None,
    }
}

#[tokio::test]
async fn result_streamed_deltas_join_into_the_text() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("a")));
    plan.push(Item::Event(text("b")));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(done_result(&items).text, "ab");
}

#[tokio::test]
async fn result_final_text_wins_over_the_deltas() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(Some("final"), None));
    plan.push(Item::Event(text("a")));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(done_result(&items).text, "final");
}

#[tokio::test]
async fn result_a_runtime_error_is_appended_to_the_text() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("a")));
    plan.push(Item::Error(super::support::ScriptError::TurnFailed));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    assert_eq!(
        result.text,
        "a\n\nHarnessError: the runtime reported a failed turn: the scripted turn failed"
    );
    assert_eq!(result.stop_reason, StopReason::RuntimeError);
}

#[tokio::test]
async fn result_usage_and_cost_are_the_difference_of_the_counters() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(Outcome {
        final_text: None,
        output_json: None,
        usage: Some(Usage {
            input_tokens: 30,
            output_tokens: 15,
            calls: 3,
        }),
        cost: Some(Decimal::new(75, 2)),
    });
    let mut session = build(&sandbox, &plan, &settings());
    session.ctx.outcome.usage = Usage {
        input_tokens: 10,
        output_tokens: 5,
        calls: 1,
    };
    session.ctx.outcome.cost = Decimal::new(25, 2);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 20,
            output_tokens: 10,
            calls: 2,
        }
    );
    assert_eq!(result.cost, Decimal::new(50, 2));
}

#[tokio::test]
async fn result_usage_and_cost_never_go_below_zero() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(Outcome {
        final_text: None,
        output_json: None,
        usage: Some(Usage {
            input_tokens: 4,
            output_tokens: 2,
            calls: 0,
        }),
        cost: Some(Decimal::new(2, 0)),
    });
    let mut session = build(&sandbox, &plan, &settings());
    session.ctx.outcome.usage = Usage {
        input_tokens: 10,
        output_tokens: 5,
        calls: 1,
    };
    session.ctx.outcome.cost = Decimal::new(5, 0);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    assert_eq!(result.usage, Usage::default());
    assert_eq!(result.cost, Decimal::ZERO);
}

#[tokio::test]
async fn result_structured_output_is_parsed_from_output_json() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(None, Some(r#"{"answer":1}"#)));
    let mut tuning = settings();
    tuning.output_schema = Some(JsonObject::new());
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 1);
    let result = done_result(&items);
    let output = result.output.as_ref().unwrap();
    assert_eq!(serde_json::to_string(output).unwrap(), r#"{"answer":1}"#);
}

#[tokio::test]
async fn result_structured_output_falls_back_to_the_last_json_object() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(
        Some(r#"note {"answer":1} then {"answer":2}"#),
        None,
    ));
    let mut tuning = settings();
    tuning.output_schema = Some(JsonObject::new());
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    let result = done_result(&items);
    let output = result.output.as_ref().unwrap();
    assert_eq!(serde_json::to_string(output).unwrap(), r#"{"answer":2}"#);
}

#[tokio::test]
async fn result_an_invalid_output_yields_done_then_output_invalid() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(Some("hello"), Some("not json")));
    let mut tuning = settings();
    tuning.output_schema = Some(JsonObject::new());
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 2);
    let Some(Ok(Event::Done { result })) = items.first() else {
        panic!("the turn did not yield Done first");
    };
    assert!(result.output.is_none());
    let Some(Err(SessionRuntimeError::Harness(HarnessError::OutputInvalid {
        message,
        raw,
        result: carried,
    }))) = items.get(1)
    else {
        panic!("the turn did not fail the output check");
    };
    assert_eq!(raw, "not json");
    assert!(!message.is_empty());
    let carried_result = carried.as_ref().expect("the error carries the result");
    assert_eq!(carried_result.text, "hello");
    assert_eq!(carried_result.stop_reason, StopReason::Done);
    assert_eq!(session.results.len(), 1);
}

#[tokio::test]
async fn result_an_empty_output_json_falls_back_to_the_text_as_the_raw_answer() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(Some("hello"), Some("")));
    let mut tuning = settings();
    tuning.output_schema = Some(JsonObject::new());
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 2);
    let Some(Err(SessionRuntimeError::Harness(HarnessError::OutputInvalid {
        message, raw, ..
    }))) = items.get(1)
    else {
        panic!("the turn did not fail the output check");
    };
    assert!(!message.is_empty());
    assert_eq!(raw, "hello");
}

#[tokio::test]
async fn result_without_a_schema_the_output_is_not_checked() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(Some("hello"), Some("not json")));
    let mut session = build(&sandbox, &plan, &settings());
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 1);
    assert!(done_result(&items).output.is_none());
}

#[tokio::test]
async fn result_each_turn_clears_the_output_json_of_the_last_one() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(Some(r#"{"answer":1}"#), Some(r#"{"answer":1}"#)));
    let mut tuning = settings();
    tuning.output_schema = Some(JsonObject::new());
    let mut session = build(&sandbox, &plan, &tuning);
    let first = drain(session.turn_events("one".to_owned(), TurnControl::default(), false)).await;
    assert!(done_result(&first).output.is_some());
    plan.set_outcome(outcome(Some("second"), None));
    let second = drain(session.turn_events("two".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(second.len(), 2);
    let Some(Ok(Event::Done { result })) = second.first() else {
        panic!("the turn did not yield Done first");
    };
    assert!(result.output.is_none());
    assert_eq!(result.text, "second");
    assert!(matches!(
        second.get(1),
        Some(Err(SessionRuntimeError::Harness(
            HarnessError::OutputInvalid { .. }
        )))
    ));
}

#[tokio::test]
async fn result_a_turn_that_did_not_finish_skips_the_output_check() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.set_outcome(outcome(None, Some(r#"{"answer":1}"#)));
    plan.push(Item::Event(tool_call("first")));
    plan.push(Item::Event(tool_call("second")));
    let mut tuning = settings();
    tuning.output_schema = Some(JsonObject::new());
    tuning.max_turns = Some(1);
    let mut session = build(&sandbox, &plan, &tuning);
    let items = drain(session.turn_events("hello".to_owned(), TurnControl::default(), false)).await;
    assert_eq!(items.len(), 2);
    let result = done_result(&items);
    assert_eq!(result.stop_reason, StopReason::MaxTurns);
    assert!(result.output.is_none());
}
