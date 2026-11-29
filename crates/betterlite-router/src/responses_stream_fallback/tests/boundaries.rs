use std::future::{Future, ready};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::support::{
    FallbackPlan, Outcome, Scene, Stream, bad_request, busy, cancel_after, completed,
    completed_item, counts, created, delta, delta_of, empty_stream, event_of, failed, failure,
    fallback_hidden, fallback_stream, generic_event, hidden_item, ids, in_progress, incomplete,
    item, object, raised, rate_limit, response_id, responses_usage, run, start, text, usage_of,
};
use crate::chat_stream_fallback::adoption::prepare;
use crate::chat_stream_fallback::usage::UsageError;
use crate::responses_stream_fallback::adoption::{adopted_hidden, apply_to_item};
use crate::responses_stream_fallback::continuation::{
    CONTINUATION_INSTRUCTION, ContinuationError, continuation_input,
};
use crate::responses_stream_fallback::events::{
    MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS, is_pre_output, is_terminal,
};
use crate::responses_stream_fallback::usage::combine_into_item;

fn fallback_plan() -> FallbackPlan {
    FallbackPlan::Stream(Box::new(fallback_stream()))
}

fn lifecycle_then_failure(count: usize) -> Stream {
    let mut served = Vec::new();
    for _ in 0..count {
        served.push(Ok(item(created("resp-primary"))));
    }
    served.push(Err(busy()));
    empty_stream().serving(served)
}

// The hold runs out at the pinned constant: one event over it reaches the client before the failure.
pub(super) async fn held_cap_stops_holding_at_the_limit() {
    let at_cap = run(Scene::new(
        lifecycle_then_failure(MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS),
        Some(fallback_plan()),
    ))
    .await;
    assert_eq!(
        ids(&at_cap),
        vec![Some("resp-fallback"), Some("resp-fallback")]
    );

    let under = run(Scene::new(
        lifecycle_then_failure(MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS - 1),
        Some(fallback_plan()),
    ))
    .await;
    assert_eq!(
        ids(&under),
        vec![Some("resp-fallback"), Some("resp-fallback")]
    );

    let over = run(Scene::new(
        lifecycle_then_failure(MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS + 1),
        Some(fallback_plan()),
    ))
    .await;
    assert_eq!(over.events.len(), MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS + 3);
    assert!(
        over.events[..=MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS]
            .iter()
            .all(|event| response_id(event_of(event)) == Some("resp-primary"))
    );
    assert_eq!(
        response_id(event_of(
            &over.events[MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS + 1]
        )),
        Some("resp-fallback")
    );
}

// A held buffer flushes whole, whether it filled to the cap or stopped one short.
pub(super) async fn flush_boundary_carries_every_held_event() {
    for count in [
        MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS - 1,
        MAX_HELD_PRE_OUTPUT_RESPONSES_EVENTS,
    ] {
        let mut served = Vec::new();
        for _ in 0..count {
            served.push(Ok(item(created("resp-1"))));
        }
        served.push(Ok(item(delta("Hi"))));
        let outcome = run(Scene::new(empty_stream().serving(served), None)).await;
        assert_eq!(outcome.events.len(), count + 1);
        assert_eq!(delta_of_last(&outcome), Some("Hi"));
    }
}

fn delta_of_last(outcome: &Outcome) -> Option<&str> {
    let event = outcome.events.last()?;
    delta_of(event_of(event))
}

pub(super) fn lifecycle_classification_boundaries() {
    for event in [
        created("resp-1"),
        in_progress("resp-1"),
        generic_event("response.queued"),
        generic_event("response.created"),
    ] {
        assert!(is_pre_output(&event));
        assert!(!is_terminal(&event));
    }
    for event in [
        completed("resp-1", None),
        incomplete("resp-1", None),
        failed("resp-1", None),
        generic_event("response.failed"),
    ] {
        assert!(is_terminal(&event));
        assert!(!is_pre_output(&event));
    }
    for event in [delta("Hi"), generic_event("response.output_item.added")] {
        assert!(!is_pre_output(&event));
        assert!(!is_terminal(&event));
    }
}

pub(super) fn continuation_input_boundaries() {
    assert_eq!(
        CONTINUATION_INSTRUCTION,
        "The previous assistant response was interrupted mid-stream. Continue exactly where it stopped \u{2014} do not repeat any of its content. Your response must read as a seamless continuation."
    );

    let absent = continuation_input(None, "Hel").expect("absent input starts empty");
    let Json::List(absent_items) = &absent else {
        panic!("the continuation input is a list");
    };
    assert_eq!(absent_items.len(), 2);

    let null = continuation_input(Some(&Json::Null), "Hel").expect("null input starts empty");
    assert_eq!(null, absent);

    let empty = continuation_input(Some(&Json::List(Vec::new())), "Hel").expect("an empty list");
    assert_eq!(empty, absent);

    let with_text =
        continuation_input(Some(&text("Say hi")), "Hel").expect("a string input is wrapped");
    let Json::List(text_items) = &with_text else {
        panic!("the continuation input is a list");
    };
    assert_eq!(text_items.len(), 3);
    let Some(Json::Object(first)) = text_items.first() else {
        panic!("the caller's message is an object");
    };
    assert_eq!(first.get("role"), Some(&text("user")));

    let empty_output = continuation_input(None, "").expect("an empty partial output is kept");
    let Json::List(empty_output_items) = &empty_output else {
        panic!("the continuation input is a list");
    };
    let Some(Json::Object(last)) = empty_output_items.last() else {
        panic!("the assistant message is an object");
    };
    assert_eq!(last.get("role"), Some(&text("assistant")));

    for (value, found) in [
        (Json::Bool(true), "a boolean"),
        (Json::Number(serde_json::Number::from(1)), "a number"),
        (Json::Object(object(&[("a", text("b"))])), "an object"),
    ] {
        let error = continuation_input(Some(&value), "Hel").expect_err("the input type is refused");
        assert_eq!(error, ContinuationError::WrongInputType { found });
    }
}

pub(super) fn usage_sum_boundaries() {
    let partial = responses_usage(i64::MAX, 0, 0);
    let mut at_limit = completed_item(completed("resp-fb", Some(counts(0, 0, 0))));
    assert_eq!(combine_into_item(&mut at_limit, &partial), Ok(()));
    assert_eq!(
        usage_of(&at_limit.event),
        Some(&responses_usage(i64::MAX, 0, 0))
    );

    let mut over_input = completed_item(completed("resp-fb", Some(counts(1, 0, 0))));
    assert_eq!(
        combine_into_item(&mut over_input, &partial),
        Err(UsageError::Overflow {
            field: String::from("input_tokens"),
        })
    );

    let partial_output = responses_usage(0, i64::MAX, 0);
    let mut over_output = completed_item(completed("resp-fb", Some(counts(0, 1, 0))));
    assert_eq!(
        combine_into_item(&mut over_output, &partial_output),
        Err(UsageError::Overflow {
            field: String::from("output_tokens"),
        })
    );

    let partial_total = responses_usage(0, 0, i64::MAX);
    let mut over_total = completed_item(completed("resp-fb", Some(counts(0, 0, 1))));
    assert_eq!(
        combine_into_item(&mut over_total, &partial_total),
        Err(UsageError::Overflow {
            field: String::from("total_tokens"),
        })
    );

    let negative = responses_usage(-5, -3, -8);
    let mut below_zero = completed_item(completed("resp-fb", Some(counts(0, 0, 0))));
    assert_eq!(combine_into_item(&mut below_zero, &negative), Ok(()));
    assert_eq!(
        usage_of(&below_zero.event),
        Some(&responses_usage(-5, -3, -8))
    );

    let some = responses_usage(1, 1, 2);
    let mut lifecycle = item(created("resp-1"));
    assert_eq!(combine_into_item(&mut lifecycle, &some), Ok(()));
    assert_eq!(usage_of(&lifecycle.event), None);

    let mut no_counts = completed_item(completed("resp-fb", None));
    assert_eq!(combine_into_item(&mut no_counts, &some), Ok(()));
    assert_eq!(usage_of(&no_counts.event), None);

    let mut generic_terminal = item(generic_event("response.completed"));
    assert_eq!(combine_into_item(&mut generic_terminal, &some), Ok(()));
    assert_eq!(usage_of(&generic_terminal.event), None);
}

pub(super) fn adoption_boundaries() {
    let fallback = prepare(fallback_hidden());
    assert_eq!(adopted_hidden(&fallback), fallback_hidden());

    let mut without_hidden = item(created("resp-1"));
    apply_to_item(&mut without_hidden, &fallback);
    assert_eq!(without_hidden.hidden, None);

    let mut empty_map = hidden_item(completed("resp-1", None), JsonObject::new());
    apply_to_item(&mut empty_map, &fallback);
    assert_eq!(empty_map.hidden, Some(fallback_hidden()));

    let mut non_dict = hidden_item(
        completed("resp-1", None),
        object(&[
            ("model_id", text("dep-item")),
            ("additional_headers", text("not a map")),
        ]),
    );
    apply_to_item(&mut non_dict, &fallback);
    let Some(merged) = non_dict.hidden.as_ref() else {
        panic!("the item keeps its hidden map");
    };
    assert_eq!(merged.get("model_id"), Some(&text("dep-fallback")));
    assert_eq!(
        merged.get("additional_headers"),
        Some(&Json::Object(object(&[("x-fallback", text("1"))])))
    );

    let mut item_headers = hidden_item(
        completed("resp-1", None),
        object(&[(
            "additional_headers",
            Json::Object(object(&[("x-item", text("9"))])),
        )]),
    );
    apply_to_item(&mut item_headers, &prepare(JsonObject::new()));
    assert_eq!(
        item_headers.hidden,
        Some(object(&[(
            "additional_headers",
            Json::Object(object(&[("x-item", text("9"))])),
        )]))
    );

    let odd = prepare(object(&[
        ("model_id", text("dep-odd")),
        ("additional_headers", text("not a map")),
    ]));
    assert_eq!(
        adopted_hidden(&odd),
        object(&[
            ("model_id", text("dep-odd")),
            ("additional_headers", Json::Object(JsonObject::new())),
        ])
    );
}

pub(super) async fn cancel_mid_primary_closes_the_source() {
    let primary = empty_stream().serving(vec![Ok(item(created("resp-1"))), Ok(item(delta("Hi")))]);
    let outcome = cancel_after(Scene::new(primary, Some(fallback_plan())), 1).await;
    assert_eq!(outcome.events.len(), 1);
    assert!(!outcome.adopted);
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn cancel_mid_fallback_closes_both() {
    let primary = empty_stream().serving(vec![Err(busy())]);
    let fallback = empty_stream().with_hidden(fallback_hidden()).serving(vec![
        Ok(item(created("resp-fallback"))),
        Ok(item(delta("late"))),
    ]);
    let outcome = cancel_after(
        Scene::new(primary, Some(FallbackPlan::Stream(Box::new(fallback)))),
        1,
    )
    .await;
    assert_eq!(ids(&outcome), vec![Some("resp-fallback")]);
    assert!(outcome.adopted);
    assert_eq!(outcome.closes, ["fallback", "primary"]);
}

pub(super) async fn close_is_idempotent() {
    let mut driver = start(Scene::new(
        empty_stream().serving(vec![Ok(item(created("resp-1")))]),
        None,
    ));
    driver.service.close().await;
    driver.service.close().await;
    let outcome = driver.outcome(Vec::new(), None);
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn raised_errors_keep_the_provider_status() {
    let primary = empty_stream().serving(vec![Err(failure(rate_limit("slow"), "", true))]);
    let plan = FallbackPlan::Fails(failure(rate_limit("again"), "", true));
    let outcome = run(Scene::new(primary, Some(plan))).await;
    assert_eq!(raised(&outcome).metadata().status_code, 429);

    let primary = empty_stream().serving(vec![Err(failure(bad_request("bad"), "", false))]);
    let outcome = run(Scene::new(primary, Some(fallback_plan()))).await;
    assert_eq!(raised(&outcome).metadata().status_code, 400);
}

#[rstest]
#[case::held_cap_stops_holding_at_the_limit(held_cap_stops_holding_at_the_limit())]
#[case::flush_boundary_carries_every_held_event(flush_boundary_carries_every_held_event())]
#[case::lifecycle_classification_boundaries({ lifecycle_classification_boundaries(); ready(()) })]
#[case::continuation_input_boundaries({ continuation_input_boundaries(); ready(()) })]
#[case::usage_sum_boundaries({ usage_sum_boundaries(); ready(()) })]
#[case::adoption_boundaries({ adoption_boundaries(); ready(()) })]
#[case::cancel_mid_primary_closes_the_source(cancel_mid_primary_closes_the_source())]
#[case::cancel_mid_fallback_closes_both(cancel_mid_fallback_closes_both())]
#[case::close_is_idempotent(close_is_idempotent())]
#[case::raised_errors_keep_the_provider_status(raised_errors_keep_the_provider_status())]
#[tokio::test]
async fn responses_stream_fallback_boundaries<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}
