use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ApiDetails;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::stream::chunk::{Choice, Chunk};
use rstest::rstest;

use super::support::{
    FallbackPlan, MODEL, Outcome, PROVIDER, Scene, Stream, authentication, bad_request, busy,
    cancel_after, choice, chunk, content_delta, context, empty_delta, failure, fallback_stream,
    internal_server, item, not_found, object, providerless_failure, raised, rate_limit,
    responses_usage, role_delta, run, start, terminal_event, text, unprocessable, usage,
    usage_chunk, without_choices,
};
use crate::chat_stream_fallback::adoption::{
    StreamItem, Streamed, adopted, apply_to_item, chunks_have_generated_content, prepare,
};
use crate::chat_stream_fallback::responses_usage::partial_responses_usage;
use crate::chat_stream_fallback::usage::{UsageError, combine, partial_usage};

fn api(status: u16) -> ErrorClass {
    ErrorClass::Api(Box::new(ApiDetails {
        context: context("api"),
        status,
    }))
}

fn details(entries: &[(&str, Option<u64>)]) -> BTreeMap<String, Option<u64>> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), *value))
        .collect()
}

fn direct(class: &ErrorClass) {
    let stream_failure = failure(class.clone(), "", false);
    assert_eq!(&stream_failure.class, class);
    assert_eq!(stream_failure.original, None);
    let raised = stream_failure.original.unwrap_or(stream_failure.class);
    assert_eq!(&raised, class);
}

fn falls_back(class: ErrorClass) {
    let expected = class.clone();
    let stream_failure = failure(class, "", false);
    assert!(matches!(
        &stream_failure.class,
        ErrorClass::MidStreamFallback(_)
    ));
    assert_eq!(stream_failure.original, Some(expected));
}

fn raises_directly(status: u16) {
    direct(&api(status));
}

pub(super) fn client_errors_stay_themselves() {
    direct(&bad_request("bad"));
    direct(&authentication("auth"));
    direct(&not_found("missing"));
    direct(&unprocessable("invalid"));
}

pub(super) fn too_many_requests_falls_back() {
    let stream_failure = failure(rate_limit("slow down"), "", true);
    let ErrorClass::MidStreamFallback(fallback_details) = &stream_failure.class else {
        panic!("a 429 becomes a fallback");
    };
    assert_eq!(fallback_details.original_status.0, 429);
    assert_eq!(fallback_details.context.message, "slow down");
    assert_eq!(fallback_details.context.model.as_deref(), Some(MODEL));
    assert_eq!(fallback_details.context.provider.as_deref(), Some(PROVIDER));
    assert_eq!(fallback_details.generated_content, "");
    assert!(fallback_details.is_pre_first_chunk);
    assert_eq!(stream_failure.original, Some(rate_limit("slow down")));
}

pub(super) fn providerless_uses_anthropic() {
    let stream_failure = providerless_failure(rate_limit("slow"));
    let ErrorClass::MidStreamFallback(fallback_details) = &stream_failure.class else {
        panic!("a providerless 429 becomes a fallback");
    };
    assert_eq!(
        fallback_details.context.provider.as_deref(),
        Some("anthropic")
    );
}

pub(super) fn status_bounds() {
    raises_directly(400);
    raises_directly(401);
    raises_directly(428);
    raises_directly(430);
    raises_directly(499);
    falls_back(api(429));
    falls_back(api(500));
    falls_back(api(599));
    falls_back(api(600));
}

async fn committed_outcome() -> Outcome {
    let primary = Stream::new(object(&[]), None)
        .serving(vec![Ok(item(chunk(content_delta("x"), None))), Err(busy())]);
    run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await
}

async fn launcher_failure_outcome() -> Outcome {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let plan = FallbackPlan::Fails(failure(internal_server("no deployment"), "", false));
    run(Scene::new(primary, Some(plan))).await
}

pub(super) async fn committed_error_fields() {
    let outcome = committed_outcome().await;
    let metadata = raised(&outcome).metadata();
    assert_eq!(metadata.status_code, 429);
    assert_eq!(metadata.code, "429");
}

pub(super) async fn launcher_error_fields() {
    let outcome = launcher_failure_outcome().await;
    let metadata = raised(&outcome).metadata();
    assert_eq!(metadata.status_code, 500);
    assert_eq!(metadata.code, "500");
}

pub(super) fn combine_overflows() {
    assert_eq!(
        combine(&usage(u64::MAX, 0, u64::MAX), &usage(1, 0, 1)),
        Err(UsageError::Overflow {
            field: String::from("prompt_tokens"),
        })
    );
    assert_eq!(
        combine(&usage(0, u64::MAX, u64::MAX), &usage(0, 1, 1)),
        Err(UsageError::Overflow {
            field: String::from("completion_tokens"),
        })
    );
    assert_eq!(
        combine(&usage(1, 1, u64::MAX), &usage(0, 0, 1)),
        Err(UsageError::Overflow {
            field: String::from("total_tokens"),
        })
    );
    assert_eq!(
        combine(&usage(2, 3, 5), &usage(10, 5, 15)),
        Ok(usage(12, 8, 20))
    );
}

pub(super) fn combine_details_rules() {
    let mut fallback = usage(1, 2, 3);
    fallback.prompt_tokens_details = Some(details(&[
        ("cached_tokens", Some(1)),
        ("fallback_only", Some(5)),
    ]));
    let mut partial = usage(4, 5, 9);
    partial.prompt_tokens_details =
        Some(details(&[("cached_tokens", Some(2)), ("unreported", None)]));
    let combined = combine(&fallback, &partial).expect("the counts fit");
    assert_eq!(
        combined.prompt_tokens_details,
        Some(details(&[
            ("cached_tokens", Some(3)),
            ("fallback_only", Some(5)),
            ("unreported", Some(0)),
        ]))
    );
    assert_eq!(combined.completion_tokens_details, None);
}

pub(super) fn combine_details_overflows() {
    let mut fallback = usage(0, 0, 0);
    fallback.completion_tokens_details = Some(details(&[("cached_tokens", Some(u64::MAX))]));
    let mut partial = usage(0, 0, 0);
    partial.completion_tokens_details = Some(details(&[("cached_tokens", Some(1))]));
    assert_eq!(
        combine(&fallback, &partial),
        Err(UsageError::Overflow {
            field: String::from("cached_tokens"),
        })
    );
}

pub(super) fn partial_usage_rules() {
    let chunks = vec![usage_chunk(10, 5, 15), usage_chunk(0, 7, 7)];
    assert_eq!(partial_usage(&chunks), Some(usage(10, 5, 15)));
    let later = vec![usage_chunk(0, 0, 0), usage_chunk(4, 6, 10)];
    assert_eq!(partial_usage(&later), Some(usage(4, 6, 10)));
    assert_eq!(partial_usage(&[chunk(empty_delta(), None)]), None);
    assert_eq!(partial_usage(&[usage_chunk(u64::MAX, 1, 0)]), None);
}

pub(super) fn partial_usage_details() {
    let mut first = usage(1, 1, 2);
    first.prompt_tokens_details = Some(details(&[("cached_tokens", Some(1))]));
    let mut second = usage(2, 2, 4);
    second.prompt_tokens_details = Some(details(&[("cached_tokens", Some(3))]));
    let chunks = vec![
        chunk(empty_delta(), Some(first)),
        chunk(empty_delta(), Some(second)),
    ];
    let partial = partial_usage(&chunks).expect("both counts are reported");
    assert_eq!(
        partial.prompt_tokens_details,
        Some(details(&[("cached_tokens", Some(3))]))
    );
}

pub(super) fn adoption_rules() {
    assert_eq!(prepare(object(&[])).headers, AdditionalHeaders::new());
    let raw = prepare(object(&[("additional_headers", text("raw"))]));
    assert_eq!(raw.headers, AdditionalHeaders::new());
    assert_eq!(adopted(&prepare(object(&[]))), None);
    assert!(adopted(&raw).is_some());
}

pub(super) fn hidden_params_merge() {
    let prepared = prepare(object(&[
        ("model_id", text("fallback")),
        (
            "additional_headers",
            Json::Object(object(&[("x", text("fb")), ("z", text("fb"))])),
        ),
    ]));
    let mut served = StreamItem {
        chunk: chunk(content_delta("x"), None),
        hidden: Some(object(&[
            ("model_id", text("item")),
            (
                "additional_headers",
                Json::Object(object(&[("x", text("item")), ("y", text("item"))])),
            ),
        ])),
    };
    apply_to_item(&mut served, &prepared);
    assert_eq!(
        served.hidden,
        Some(object(&[
            ("model_id", text("fallback")),
            (
                "additional_headers",
                Json::Object(object(&[
                    ("x", text("fb")),
                    ("y", text("item")),
                    ("z", text("fb")),
                ])),
            ),
        ]))
    );
    let mut bare = item(chunk(empty_delta(), None));
    apply_to_item(&mut bare, &prepared);
    assert_eq!(bare.hidden, None);
}

pub(super) fn generated_content_first_choice() {
    assert!(!chunks_have_generated_content(&[]));
    assert!(!chunks_have_generated_content(&[
        chunk(empty_delta(), None),
        without_choices(empty_delta()),
    ]));
    let second_choice = Chunk {
        choices: vec![
            choice(empty_delta()),
            Choice {
                index: 1,
                ..choice(content_delta("second"))
            },
        ],
        ..chunk(empty_delta(), None)
    };
    assert!(!chunks_have_generated_content(&[second_choice]));
    assert!(chunks_have_generated_content(&[
        chunk(role_delta("assistant"), None),
        chunk(content_delta("x"), None),
    ]));
}

pub(super) async fn cancel_before_output() {
    let primary = Stream::new(object(&[]), None).serving(vec![
        Ok(item(chunk(role_delta("assistant"), None))),
        Ok(item(chunk(content_delta("late"), None))),
    ]);
    let outcome = cancel_after(
        Scene::new(
            primary,
            Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
        ),
        1,
    )
    .await;
    assert_eq!(outcome.events.len(), 1);
    assert!(outcome.error.is_none());
    assert!(!outcome.adopted);
    assert_eq!(outcome.closes, ["primary", "slot"]);
}

pub(super) async fn cancel_after_fallback_item() {
    let primary = Stream::new(object(&[]), None).serving(vec![
        Ok(item(chunk(role_delta("assistant"), None))),
        Err(busy()),
    ]);
    let fallback = fallback_stream().serving(vec![
        Ok(item(chunk(content_delta("first"), None))),
        Ok(item(chunk(content_delta("second"), None))),
    ]);
    let outcome = cancel_after(
        Scene::new(primary, Some(FallbackPlan::Stream(Box::new(fallback)))),
        2,
    )
    .await;
    assert_eq!(outcome.events.len(), 2);
    assert!(outcome.adopted);
    assert_eq!(outcome.closes, ["primary", "slot", "primary", "fallback"]);
}

pub(super) async fn cancel_after_empty() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let outcome = cancel_after(Scene::new(primary, Some(FallbackPlan::NonStreaming)), 1).await;
    assert_eq!(outcome.events, vec![Streamed::Empty]);
    assert!(!outcome.adopted);
    assert_eq!(outcome.closes, ["primary", "slot", "primary"]);
}

pub(super) async fn cancel_without_slot() {
    let primary =
        Stream::new(object(&[]), None).serving(vec![Ok(item(chunk(content_delta("text"), None)))]);
    let mut scene = Scene::new(primary, None);
    scene.with_slot = false;
    let outcome = cancel_after(scene, 1).await;
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn close_twice_releases_once() {
    let primary = Stream::new(object(&[]), None).serving(vec![
        Ok(item(chunk(role_delta("assistant"), None))),
        Ok(item(chunk(content_delta("late"), None))),
    ]);
    let mut driver = start(Scene::new(primary, None));
    let (events, error) = driver.take(Some(1)).await;
    assert_eq!(events.len(), 1);
    assert!(error.is_none());
    driver.service.close().await;
    driver.service.close().await;
    let next = driver.service.next().await;
    assert!(next.expect("a closed stream ends").is_none());
    assert_eq!(driver.log.entries(), ["primary", "slot"]);
}

pub(super) async fn primary_end_releases_slot() {
    let primary = Stream::new(object(&[]), None).serving(vec![
        Ok(item(chunk(role_delta("assistant"), None))),
        Ok(item(chunk(content_delta("text"), None))),
    ]);
    let outcome = run(Scene::new(primary, None)).await;
    assert_eq!(outcome.events.len(), 2);
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary", "slot"]);
}

pub(super) async fn exhausted_launcher_raises() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let outcome = run(Scene::new(primary, None)).await;
    let class = raised(&outcome);
    assert_eq!(
        class,
        &internal_server("the fallback walk had no scripted answer")
    );
    assert_eq!(outcome.launches.len(), 1);
}

pub(super) async fn disable_flag_bounds() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let mut scene = Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    );
    scene
        .kwargs
        .insert(String::from("disable_fallbacks"), text("true"));
    let outcome = run(scene).await;
    assert!(
        !outcome
            .launches
            .first()
            .expect("one launch")
            .disable_fallbacks
    );
}

// The bridge chunks answer first, as LiteLLM checks the iterator's collected chunks before its completed response.
pub(super) fn responses_usage_bridge_precedes_terminal() {
    let chunks = vec![usage_chunk(1, 2, 3)];
    let completed = terminal_event("response.completed", 4, 5, 9);
    assert_eq!(
        partial_responses_usage(&chunks, Some(&completed)),
        Some(responses_usage(1, 2, 3))
    );
}

// A chat count pair the builder cannot total falls through to the terminal event, or to no usage.
pub(super) fn responses_usage_overflow_falls_through() {
    let overflowing = vec![usage_chunk(u64::MAX, 1, 0)];
    let completed = terminal_event("response.incomplete", 2, 3, 5);
    assert_eq!(
        partial_responses_usage(&overflowing, Some(&completed)),
        Some(responses_usage(2, 3, 5))
    );
    assert_eq!(partial_responses_usage(&overflowing, None), None);
}

// A count past i64 cannot fill a ResponseAPIUsage field, so the bridge usage is not recoverable.
pub(super) fn responses_usage_beyond_i64_falls_through() {
    let huge = vec![usage_chunk(u64::MAX, 0, u64::MAX)];
    assert_eq!(partial_responses_usage(&huge, None), None);
    let completed = terminal_event("response.completed", 2, 3, 5);
    assert_eq!(
        partial_responses_usage(&huge, Some(&completed)),
        Some(responses_usage(2, 3, 5))
    );
}

// A reported zero is the count that was reported, not a missing count.
pub(super) fn responses_usage_keeps_zero_counts() {
    let zero = vec![usage_chunk(0, 0, 0)];
    assert_eq!(
        partial_responses_usage(&zero, None),
        Some(responses_usage(0, 0, 0))
    );
}

// Every terminal event reports its response's usage.
pub(super) fn responses_usage_terminal_variants() {
    for kind in [
        "response.completed",
        "response.failed",
        "response.incomplete",
    ] {
        let terminal = terminal_event(kind, 2, 3, 5);
        assert_eq!(
            partial_responses_usage(&[], Some(&terminal)),
            Some(responses_usage(2, 3, 5))
        );
    }
}

#[rstest]
#[case::client_errors_stay_themselves({ client_errors_stay_themselves(); ready(()) })]
#[case::too_many_requests_falls_back({ too_many_requests_falls_back(); ready(()) })]
#[case::providerless_uses_anthropic({ providerless_uses_anthropic(); ready(()) })]
#[case::status_bounds({ status_bounds(); ready(()) })]
#[case::committed_error_fields(committed_error_fields())]
#[case::launcher_error_fields(launcher_error_fields())]
#[case::combine_overflows({ combine_overflows(); ready(()) })]
#[case::combine_details_rules({ combine_details_rules(); ready(()) })]
#[case::combine_details_overflows({ combine_details_overflows(); ready(()) })]
#[case::partial_usage_rules({ partial_usage_rules(); ready(()) })]
#[case::partial_usage_details({ partial_usage_details(); ready(()) })]
#[case::adoption_rules({ adoption_rules(); ready(()) })]
#[case::hidden_params_merge({ hidden_params_merge(); ready(()) })]
#[case::generated_content_first_choice({ generated_content_first_choice(); ready(()) })]
#[case::cancel_before_output(cancel_before_output())]
#[case::cancel_after_fallback_item(cancel_after_fallback_item())]
#[case::cancel_after_empty(cancel_after_empty())]
#[case::cancel_without_slot(cancel_without_slot())]
#[case::close_twice_releases_once(close_twice_releases_once())]
#[case::primary_end_releases_slot(primary_end_releases_slot())]
#[case::exhausted_launcher_raises(exhausted_launcher_raises())]
#[case::disable_flag_bounds(disable_flag_bounds())]
#[case::responses_usage_bridge_precedes_terminal({ responses_usage_bridge_precedes_terminal(); ready(()) })]
#[case::responses_usage_overflow_falls_through({ responses_usage_overflow_falls_through(); ready(()) })]
#[case::responses_usage_beyond_i64_falls_through({ responses_usage_beyond_i64_falls_through(); ready(()) })]
#[case::responses_usage_keeps_zero_counts({ responses_usage_keeps_zero_counts(); ready(()) })]
#[case::responses_usage_terminal_variants({ responses_usage_terminal_variants(); ready(()) })]
#[tokio::test]
async fn chat_stream_fallback_boundaries<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}
