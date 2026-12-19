use std::future::Future;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use rstest::rstest;

use super::support::{
    Chains, FallbackPlan, MODEL, PROVIDER, Scene, Stream, bad_request, busy, completed,
    completed_item, content_policy, counts, created, delta, delta_of, event_of, failed, failure,
    fallback_hidden, fallback_stream, generic_event, hidden_item, hidden_of, ids, in_progress,
    incomplete, item, launch, object, raised, rate_limit, response_id, responses_usage, run, text,
    usage_chunk, usage_of, whole_of, whole_response, wrapped,
};
use crate::chat_stream_fallback::ports::StreamFailure;
use crate::chat_stream_fallback::usage::UsageError;
use crate::fallback_attempts::error::FallbackError;
use crate::responses_stream_fallback::ResponsesStreamFallbackError;
use crate::responses_stream_fallback::adoption::StreamItem;
use crate::responses_stream_fallback::continuation::{CONTINUATION_INSTRUCTION, ContinuationError};

fn primary_hidden() -> JsonObject {
    object(&[
        ("model_id", text("dep-primary")),
        (
            "additional_headers",
            Json::Object(object(&[("x-primary", text("1"))])),
        ),
    ])
}

// The first attempt that announces itself and then fails mid-stream.
fn failing_after_created() -> Stream {
    Stream::default()
        .with_hidden(primary_hidden())
        .serving(vec![Ok(item(created("resp-primary"))), Err(busy())])
}

// The first attempt that announces itself twice and then fails mid-stream.
fn failing_after_announcing_twice() -> Stream {
    Stream::default().serving(vec![
        Ok(item(created("resp-created"))),
        Ok(item(in_progress("resp-progress"))),
        Err(busy()),
    ])
}

// The first attempt that fails before serving anything, with the text its wrapper had already written.
fn failing_immediately(generated: &str, pre_first_chunk: bool) -> Stream {
    Stream::default().serving(vec![Err(failure(
        rate_limit("busy"),
        generated,
        pre_first_chunk,
    ))])
}

fn fallback_with(steps: Vec<Result<StreamItem, StreamFailure>>) -> FallbackPlan {
    FallbackPlan::Stream(Box::new(
        Stream::default()
            .with_hidden(fallback_hidden())
            .serving(steps),
    ))
}

fn fallback_terminal() -> FallbackPlan {
    fallback_with(vec![Ok(completed_item(completed(
        "resp-fallback",
        Some(counts(2, 3, 5)),
    )))])
}

// The continuation list the launch carries, which every caller's input is rewritten into.
fn continuation_items(launch_input: Option<&Json>) -> Vec<Json> {
    let Some(Json::List(items)) = launch_input else {
        panic!("the launch input is a continuation list");
    };
    items.clone()
}

fn message_of(item: &Json) -> (String, String, String) {
    let Json::Object(fields) = item else {
        panic!("a continuation item is a message object");
    };
    let Some(Json::List(content)) = fields.get("content") else {
        panic!("a message carries content parts");
    };
    let Some(Json::Object(part)) = content.first() else {
        panic!("a message part is an object");
    };
    (
        field(fields, "role"),
        field(part, "type"),
        field(part, "text"),
    )
}

fn field(fields: &JsonObject, key: &str) -> String {
    let Some(Json::Text(value)) = fields.get(key) else {
        panic!("the message carries the text field it needs");
    };
    value.clone()
}

pub(super) async fn lifecycle_events_are_flushed_before_output() {
    let primary = Stream::default()
        .with_hidden(primary_hidden())
        .serving(vec![
            Ok(item(created("resp-1"))),
            Ok(item(in_progress("resp-1"))),
            Ok(item(delta("Hi"))),
        ]);
    let outcome = run(Scene::new(primary, None)).await;
    assert_eq!(ids(&outcome), vec![Some("resp-1"), Some("resp-1"), None]);
    assert_eq!(delta_of(event_of(&outcome.events[2])), Some("Hi"));
    assert!(outcome.error.is_none());
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
    assert!(!outcome.adopted);
    assert_eq!(outcome.hidden, primary_hidden());
}

pub(super) async fn held_events_flush_at_a_normal_end() {
    let primary = Stream::default().serving(vec![
        Ok(item(created("resp-1"))),
        Ok(item(in_progress("resp-2"))),
    ]);
    let outcome = run(Scene::new(primary, None)).await;
    assert_eq!(ids(&outcome), vec![Some("resp-1"), Some("resp-2")]);
    assert!(outcome.error.is_none());
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn terminal_event_becomes_the_completed_response() {
    let terminal = completed("resp-1", Some(counts(2, 3, 5)));
    let primary = Stream::default().serving(vec![
        Ok(item(created("resp-1"))),
        Ok(completed_item(terminal)),
        Ok(completed_item(completed("resp-2", Some(counts(4, 1, 5))))),
    ]);
    let outcome = run(Scene::new(primary, None)).await;
    assert_eq!(
        ids(&outcome),
        vec![Some("resp-1"), Some("resp-1"), Some("resp-2")]
    );
    let Some(completed_event) = outcome.completed.as_ref() else {
        panic!("the wrapper latched the first terminal event it forwarded");
    };
    assert_eq!(response_id(completed_event), Some("resp-1"));
    assert_eq!(usage_of(completed_event), Some(&responses_usage(2, 3, 5)));
}

pub(super) async fn latched_terminal_reaches_the_wrapper() {
    let primary = Stream::default().latching(completed("resp-latched", Some(counts(4, 0, 4))));
    let outcome = run(Scene::new(primary, None)).await;
    assert!(outcome.events.is_empty());
    let Some(completed_event) = outcome.completed.as_ref() else {
        panic!("the source's latched terminal reaches the wrapper");
    };
    assert_eq!(response_id(completed_event), Some("resp-latched"));
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn fallback_drops_the_held_announcement() {
    let outcome = run(Scene::new(
        failing_after_created(),
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    assert_eq!(
        ids(&outcome),
        vec![Some("resp-fallback"), Some("resp-fallback")]
    );
    assert!(outcome.error.is_none());
    assert!(outcome.adopted);
    assert_eq!(outcome.hidden, fallback_hidden());
    assert_eq!(outcome.provider.as_deref(), Some(PROVIDER));
    assert_eq!(outcome.model, MODEL);
    assert_eq!(outcome.closes, ["fallback", "primary"]);
}

pub(super) async fn launch_failure_replays_the_held_announcement() {
    let plan = FallbackPlan::Fails(failure(rate_limit("again"), "", true));
    let outcome = run(Scene::new(failing_after_announcing_twice(), Some(plan))).await;
    assert_eq!(
        ids(&outcome),
        vec![Some("resp-created"), Some("resp-progress")]
    );
    assert_eq!(raised(&outcome), &rate_limit("again"));
    assert_eq!(outcome.launches.len(), 1);
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn fallback_failure_before_its_first_item_replays() {
    let plan = fallback_with(vec![Err(failure(rate_limit("fallback died"), "", false))]);
    let outcome = run(Scene::new(failing_after_announcing_twice(), Some(plan))).await;
    assert_eq!(
        ids(&outcome),
        vec![Some("resp-created"), Some("resp-progress")]
    );
    assert_eq!(raised(&outcome), &rate_limit("fallback died"));
    assert_eq!(outcome.closes, ["fallback", "primary"]);
}

pub(super) async fn fallback_failure_after_output_keeps_the_announcement_out() {
    let plan = fallback_with(vec![
        Ok(item(delta("late"))),
        Err(failure(rate_limit("fallback died"), "", false)),
    ]);
    let outcome = run(Scene::new(failing_after_created(), Some(plan))).await;
    assert_eq!(outcome.events.len(), 1);
    assert_eq!(delta_of(event_of(&outcome.events[0])), Some("late"));
    assert_eq!(raised(&outcome), &rate_limit("fallback died"));
    assert_eq!(outcome.closes, ["fallback", "primary"]);
}

pub(super) async fn empty_fallback_stream_ends_the_walk() {
    let plan = fallback_with(Vec::new());
    let outcome = run(Scene::new(failing_after_created(), Some(plan))).await;
    assert!(outcome.events.is_empty());
    assert!(outcome.error.is_none());
    assert!(outcome.adopted);
    assert_eq!(outcome.closes, ["fallback", "primary"]);
}

pub(super) async fn non_streaming_fallback_yields_the_whole_response() {
    let plan = FallbackPlan::NonStreaming {
        response: whole_response("resp-whole"),
        hidden: fallback_hidden(),
    };
    let outcome = run(Scene::new(failing_after_created(), Some(plan))).await;
    assert_eq!(outcome.events.len(), 1);
    assert_eq!(whole_of(&outcome.events[0]).id, "resp-whole");
    assert!(outcome.error.is_none());
    assert!(outcome.adopted);
    assert_eq!(outcome.hidden, fallback_hidden());
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn continuation_input_carries_the_partial_output() {
    let outcome = run(Scene::new(
        failing_immediately("Half", false),
        Some(fallback_terminal()),
    ))
    .await;
    let recorded = launch(&outcome);
    let items = continuation_items(recorded.kwargs.get("input"));
    assert_eq!(items.len(), 3);
    assert_eq!(
        message_of(&items[0]),
        expected_message("user", "input_text", "Say hi")
    );
    assert_eq!(
        message_of(&items[1]),
        expected_message("developer", "input_text", CONTINUATION_INSTRUCTION)
    );
    assert_eq!(
        message_of(&items[2]),
        expected_message("assistant", "output_text", "Half")
    );
    assert_eq!(
        recorded.kwargs.get("original_function"),
        Some(&text("_ageneric_api_call_with_fallbacks_responses_attempt"))
    );
    assert_eq!(recorded.model_group, MODEL);
    assert!(!recorded.include_fallback_errors);
    assert!(!recorded.disable_fallbacks);
}

fn expected_message(role: &str, part: &str, content: &str) -> (String, String, String) {
    (role.to_owned(), part.to_owned(), content.to_owned())
}

pub(super) async fn continuation_keeps_the_caller_input() {
    let marker = Json::Object(object(&[
        ("type", text("item_reference")),
        ("id", text("msg-1")),
    ]));
    let mut list_scene = Scene::new(
        failing_immediately("Half", false),
        Some(fallback_terminal()),
    );
    list_scene
        .kwargs
        .insert(String::from("input"), Json::List(vec![marker.clone()]));
    let list_outcome = run(list_scene).await;
    let list_items = continuation_items(launch(&list_outcome).kwargs.get("input"));
    assert_eq!(list_items.len(), 3);
    assert_eq!(list_items[0], marker);
    assert_eq!(message_of(&list_items[1]).0, "developer");
    assert_eq!(message_of(&list_items[2]).0, "assistant");

    let mut absent_scene = Scene::new(
        failing_immediately("Half", false),
        Some(fallback_terminal()),
    );
    let _removed = absent_scene.kwargs.shift_remove("input");
    let absent_outcome = run(absent_scene).await;
    let absent_items = continuation_items(launch(&absent_outcome).kwargs.get("input"));
    assert_eq!(absent_items.len(), 2);
    assert_eq!(message_of(&absent_items[0]).0, "developer");
    assert_eq!(
        message_of(&absent_items[1]),
        (
            String::from("assistant"),
            String::from("output_text"),
            String::from("Half")
        )
    );
}

pub(super) async fn pre_first_chunk_keeps_the_original_input() {
    let outcome = run(Scene::new(
        failing_immediately("Half", true),
        Some(fallback_terminal()),
    ))
    .await;
    assert_eq!(launch(&outcome).kwargs.get("input"), Some(&text("Say hi")));
}

pub(super) async fn no_generated_content_keeps_the_original_input() {
    let outcome = run(Scene::new(
        failing_immediately("", false),
        Some(fallback_terminal()),
    ))
    .await;
    assert_eq!(launch(&outcome).kwargs.get("input"), Some(&text("Say hi")));
}

pub(super) async fn usage_combines_on_the_fallback_terminal() {
    let primary = Stream::default()
        .latching(completed("resp-primary", Some(counts(10, 5, 15))))
        .serving(vec![Err(busy())]);
    let fallback = fallback_with(vec![Ok(completed_item(completed(
        "resp-fallback",
        Some(counts(2, 3, 5)),
    )))]);
    let outcome = run(Scene::new(primary, Some(fallback))).await;
    assert_eq!(ids(&outcome), vec![Some("resp-fallback")]);
    let event = event_of(&outcome.events[0]);
    assert_eq!(usage_of(event), Some(&responses_usage(12, 8, 20)));
    let Some(combined) = usage_of(event) else {
        panic!("the terminal event reports usage");
    };
    assert!(combined.input_tokens_details.is_none());
    assert!(combined.output_tokens_details.is_none());
    assert!(combined.cost.is_none());
    assert!(combined.extra.is_empty());
    let Some(completed_event) = outcome.completed.as_ref() else {
        panic!("the wrapper latched the fallback's terminal");
    };
    assert_eq!(response_id(completed_event), Some("resp-fallback"));
}

pub(super) async fn usage_combines_on_failed_and_incomplete_terminals() {
    let combined = responses_usage(12, 8, 20);
    for terminal in [
        failed("resp-fallback", Some(counts(2, 3, 5))),
        incomplete("resp-fallback", Some(counts(2, 3, 5))),
    ] {
        let primary = Stream::default()
            .latching(completed("resp-primary", Some(counts(10, 5, 15))))
            .serving(vec![Err(busy())]);
        let plan = fallback_with(vec![Ok(completed_item(terminal))]);
        let outcome = run(Scene::new(primary, Some(plan))).await;
        assert_eq!(usage_of(event_of(&outcome.events[0])), Some(&combined));
    }

    let primary = Stream::default()
        .latching(completed("resp-primary", Some(counts(i64::MAX, 0, 0))))
        .serving(vec![Err(busy())]);
    let plan = fallback_with(vec![Ok(completed_item(failed(
        "resp-fallback",
        Some(counts(1, 0, 0)),
    )))]);
    let outcome = run(Scene::new(primary, Some(plan))).await;
    let Some(ResponsesStreamFallbackError::Usage(error)) = outcome.error.as_ref() else {
        panic!("the usage overflow is typed");
    };
    assert_eq!(
        error,
        &UsageError::Overflow {
            field: String::from("input_tokens"),
        }
    );
}

pub(super) async fn usage_without_partial_leaves_fallback_counts() {
    let primary = Stream::default().serving(vec![Ok(item(created("resp-primary"))), Err(busy())]);
    let outcome = run(Scene::new(primary, Some(fallback_terminal()))).await;
    let event = event_of(&outcome.events[0]);
    assert_eq!(usage_of(event), Some(&responses_usage(2, 3, 5)));
}

pub(super) async fn usage_without_fallback_counts_is_unchanged() {
    let primary = Stream::default()
        .latching(completed("resp-primary", Some(counts(10, 5, 15))))
        .serving(vec![Err(busy())]);
    let fallback = fallback_with(vec![Ok(completed_item(completed("resp-fallback", None)))]);
    let outcome = run(Scene::new(primary, Some(fallback))).await;
    assert_eq!(usage_of(event_of(&outcome.events[0])), None);
}

pub(super) async fn usage_skips_non_terminal_events() {
    let primary = Stream::default()
        .latching(completed("resp-primary", Some(counts(10, 5, 15))))
        .serving(vec![Err(busy())]);
    let fallback = fallback_with(vec![Ok(item(delta("late")))]);
    let outcome = run(Scene::new(primary, Some(fallback))).await;
    assert_eq!(delta_of(event_of(&outcome.events[0])), Some("late"));
    assert_eq!(usage_of(event_of(&outcome.events[0])), None);
    assert!(outcome.error.is_none());
}

pub(super) async fn item_hidden_params_merge_the_adoption() {
    let item_hidden = object(&[
        ("model_id", text("dep-item")),
        (
            "additional_headers",
            Json::Object(object(&[("x-item", text("9")), ("x-shared", text("item"))])),
        ),
    ]);
    let fallback_hidden_map = object(&[
        ("model_id", text("dep-fallback")),
        (
            "additional_headers",
            Json::Object(object(&[
                ("x-fallback", text("1")),
                ("x-shared", text("fallback")),
            ])),
        ),
    ]);
    let plan = FallbackPlan::Stream(Box::new(
        Stream::default()
            .with_hidden(fallback_hidden_map)
            .serving(vec![Ok(hidden_item(
                completed("resp-fallback", None),
                item_hidden,
            ))]),
    ));
    let outcome = run(Scene::new(failing_after_created(), Some(plan))).await;
    let expected = object(&[
        ("model_id", text("dep-fallback")),
        (
            "additional_headers",
            Json::Object(object(&[
                ("x-item", text("9")),
                ("x-shared", text("fallback")),
                ("x-fallback", text("1")),
            ])),
        ),
    ]);
    assert_eq!(hidden_of(&outcome.events[0]), Some(&expected));
}

pub(super) async fn items_without_hidden_params_are_left_alone() {
    let plan = fallback_with(vec![Ok(item(delta("late")))]);
    let outcome = run(Scene::new(failing_after_created(), Some(plan))).await;
    assert_eq!(hidden_of(&outcome.events[0]), None);
}

pub(super) async fn fallback_terminal_is_sniffed() {
    let outcome = run(Scene::new(
        failing_after_created(),
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    let Some(completed_event) = outcome.completed.as_ref() else {
        panic!("the wrapper latched the fallback's terminal");
    };
    assert_eq!(response_id(completed_event), Some("resp-fallback"));
}

pub(super) async fn request_chain_overrides_the_configured_one() {
    let mut scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    scene.chains = Chains::with_fallbacks(Json::List(vec![text("configured")]));
    scene
        .kwargs
        .insert(String::from("fallbacks"), Json::List(vec![text("request")]));
    let outcome = run(scene).await;
    let launch = launch(&outcome);
    assert_eq!(launch.fallbacks, Json::List(vec![text("request")]));
    assert_eq!(launch.context_window_fallbacks, Json::Null);
    assert_eq!(launch.content_policy_fallbacks, Json::Null);
}

pub(super) async fn null_request_chain_overrides_the_configured_one() {
    let mut scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    scene.chains = Chains::with_fallbacks(Json::List(vec![text("configured")]));
    scene.kwargs.insert(String::from("fallbacks"), Json::Null);
    let outcome = run(scene).await;
    assert_eq!(launch(&outcome).fallbacks, Json::Null);
}

// A request that carries no chain key launches with the router's configured chains, each on its own.
pub(super) async fn configured_chains_reach_the_launch() {
    let configured_fallbacks = Json::List(vec![text("configured-fallbacks")]);
    let configured_context = Json::List(vec![text("configured-context")]);
    let configured_policy = Json::List(vec![text("configured-policy")]);

    let mut fallbacks_scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    fallbacks_scene.chains.fallbacks = configured_fallbacks.clone();
    let fallbacks_outcome = run(fallbacks_scene).await;
    let fallbacks_launch = launch(&fallbacks_outcome);
    assert_eq!(fallbacks_launch.fallbacks, configured_fallbacks);
    assert_eq!(fallbacks_launch.context_window_fallbacks, Json::Null);
    assert_eq!(fallbacks_launch.content_policy_fallbacks, Json::Null);

    let mut context_scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    context_scene.chains.context_window = configured_context.clone();
    let context_outcome = run(context_scene).await;
    let context_launch = launch(&context_outcome);
    assert_eq!(context_launch.fallbacks, Json::Null);
    assert_eq!(context_launch.context_window_fallbacks, configured_context);
    assert_eq!(context_launch.content_policy_fallbacks, Json::Null);

    let mut policy_scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    policy_scene.chains.content_policy = configured_policy.clone();
    let policy_outcome = run(policy_scene).await;
    let policy_launch = launch(&policy_outcome);
    assert_eq!(policy_launch.fallbacks, Json::Null);
    assert_eq!(policy_launch.context_window_fallbacks, Json::Null);
    assert_eq!(policy_launch.content_policy_fallbacks, configured_policy);
}

pub(super) async fn fallback_flags_reach_the_launch() {
    let mut request_scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    request_scene
        .kwargs
        .insert(String::from("disable_fallbacks"), Json::Bool(true));
    let request_outcome = run(request_scene).await;
    assert!(launch(&request_outcome).disable_fallbacks);

    let mut metadata_scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    metadata_scene.kwargs.insert(
        String::from("litellm_metadata"),
        Json::Object(object(&[("_disable_fallbacks", Json::Bool(true))])),
    );
    let metadata_outcome = run(metadata_scene).await;
    assert!(launch(&metadata_outcome).disable_fallbacks);

    let mut errors_scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    errors_scene
        .kwargs
        .insert(String::from("include_fallback_errors"), Json::Bool(true));
    let errors_outcome = run(errors_scene).await;
    assert!(launch(&errors_outcome).include_fallback_errors);
}

pub(super) async fn content_policy_trigger_is_unwrapped() {
    let primary = Stream::default().serving(vec![Err(wrapped(content_policy("refused")))]);
    let outcome = run(Scene::new(primary, Some(fallback_terminal()))).await;
    assert_eq!(launch(&outcome).failure, content_policy("refused"));
}

pub(super) async fn non_mid_stream_failure_raises_without_a_launch() {
    let primary = Stream::default().serving(vec![
        Ok(item(created("resp-primary"))),
        Err(failure(bad_request("bad"), "", false)),
    ]);
    let outcome = run(Scene::new(primary, Some(fallback_terminal()))).await;
    assert_eq!(ids(&outcome), vec![Some("resp-primary")]);
    assert_eq!(raised(&outcome), &bad_request("bad"));
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn generic_terminal_event_is_sniffed() {
    let primary = Stream::default().serving(vec![Ok(item(generic_event("response.completed")))]);
    let outcome = run(Scene::new(primary, None)).await;
    assert_eq!(outcome.events.len(), 1);
    let Some(completed_event) = outcome.completed.as_ref() else {
        panic!("the generic terminal event counts as the completed response");
    };
    assert!(matches!(
        completed_event,
        ResponsesAPIStreamingResponse::Generic(_)
    ));
}

pub(super) async fn queued_lifecycle_event_is_held() {
    let primary = Stream::default().serving(vec![
        Ok(item(generic_event("response.queued"))),
        Err(busy()),
    ]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    assert_eq!(
        ids(&outcome),
        vec![Some("resp-fallback"), Some("resp-fallback")]
    );
}

pub(super) async fn wrong_input_type_is_typed() {
    let mut scene = Scene::new(
        failing_immediately("Half", false),
        Some(fallback_terminal()),
    );
    scene.kwargs.insert(String::from("input"), Json::Bool(true));
    let outcome = run(scene).await;
    let Some(ResponsesStreamFallbackError::Continuation(ContinuationError::WrongInputType {
        found,
    })) = outcome.error.as_ref()
    else {
        panic!("the continuation failure is typed");
    };
    assert_eq!(*found, "a boolean");
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary"]);
}

pub(super) async fn metadata_bucket_type_is_typed() {
    let mut scene = Scene::new(failing_after_created(), Some(fallback_terminal()));
    scene
        .kwargs
        .insert(String::from("litellm_metadata"), text("not a bucket"));
    let outcome = run(scene).await;
    let Some(ResponsesStreamFallbackError::Preparation(FallbackError::InvalidField {
        field,
        expected,
    })) = outcome.error.as_ref()
    else {
        panic!("the kwargs update failure is typed");
    };
    assert_eq!(field, "litellm_metadata");
    assert_eq!(*expected, "an object");
    assert!(outcome.launches.is_empty());
    assert_eq!(ids(&outcome), vec![Some("resp-primary")]);
}

pub(super) async fn usage_overflow_is_typed() {
    let primary = Stream::default()
        .latching(completed("resp-primary", Some(counts(i64::MAX, 0, 0))))
        .serving(vec![Err(busy())]);
    let fallback = fallback_with(vec![Ok(completed_item(completed(
        "resp-fallback",
        Some(counts(1, 0, 0)),
    )))]);
    let outcome = run(Scene::new(primary, Some(fallback))).await;
    let Some(ResponsesStreamFallbackError::Usage(error)) = outcome.error.as_ref() else {
        panic!("the usage overflow is typed");
    };
    assert_eq!(
        error,
        &UsageError::Overflow {
            field: String::from("input_tokens"),
        }
    );
    assert!(outcome.events.is_empty());
    assert_eq!(outcome.closes, ["fallback", "primary"]);
}

// A failed first attempt that bridged its chat chunks reports their counts, not the native terminal's.
pub(super) async fn bridged_chunk_usage_is_combined() {
    let mut primary =
        Stream::default().serving(vec![Ok(item(created("resp-primary"))), Err(busy())]);
    primary.collected = vec![usage_chunk(4, 6, 10)];
    let outcome = run(Scene::new(primary, Some(fallback_terminal()))).await;
    assert_eq!(
        usage_of(event_of(&outcome.events[0])),
        Some(&responses_usage(6, 9, 15))
    );
}

// The wrapper's identity before any fallback stays the first attempt's.
pub(super) async fn first_attempt_identity_is_kept() {
    let primary = Stream::default()
        .with_hidden(primary_hidden())
        .serving(vec![Ok(item(created("resp-1")))]);
    let outcome = run(Scene::new(primary, None)).await;
    assert_eq!(outcome.model, MODEL);
    assert_eq!(outcome.provider.as_deref(), Some(PROVIDER));
    assert_eq!(outcome.hidden, primary_hidden());
    assert!(!outcome.adopted);
    assert!(outcome.completed.is_none());
}

#[rstest]
#[case::lifecycle_events_are_flushed_before_output(lifecycle_events_are_flushed_before_output())]
#[case::held_events_flush_at_a_normal_end(held_events_flush_at_a_normal_end())]
#[case::terminal_event_becomes_the_completed_response(
    terminal_event_becomes_the_completed_response()
)]
#[case::latched_terminal_reaches_the_wrapper(latched_terminal_reaches_the_wrapper())]
#[case::fallback_drops_the_held_announcement(fallback_drops_the_held_announcement())]
#[case::launch_failure_replays_the_held_announcement(launch_failure_replays_the_held_announcement())]
#[case::fallback_failure_before_its_first_item_replays(
    fallback_failure_before_its_first_item_replays()
)]
#[case::fallback_failure_after_output_keeps_the_announcement_out(
    fallback_failure_after_output_keeps_the_announcement_out()
)]
#[case::empty_fallback_stream_ends_the_walk(empty_fallback_stream_ends_the_walk())]
#[case::non_streaming_fallback_yields_the_whole_response(
    non_streaming_fallback_yields_the_whole_response()
)]
#[case::continuation_input_carries_the_partial_output(
    continuation_input_carries_the_partial_output()
)]
#[case::continuation_keeps_the_caller_input(continuation_keeps_the_caller_input())]
#[case::pre_first_chunk_keeps_the_original_input(pre_first_chunk_keeps_the_original_input())]
#[case::no_generated_content_keeps_the_original_input(
    no_generated_content_keeps_the_original_input()
)]
#[case::usage_combines_on_the_fallback_terminal(usage_combines_on_the_fallback_terminal())]
#[case::usage_without_partial_leaves_fallback_counts(usage_without_partial_leaves_fallback_counts())]
#[case::usage_without_fallback_counts_is_unchanged(usage_without_fallback_counts_is_unchanged())]
#[case::usage_skips_non_terminal_events(usage_skips_non_terminal_events())]
#[case::item_hidden_params_merge_the_adoption(item_hidden_params_merge_the_adoption())]
#[case::items_without_hidden_params_are_left_alone(items_without_hidden_params_are_left_alone())]
#[case::fallback_terminal_is_sniffed(fallback_terminal_is_sniffed())]
#[case::request_chain_overrides_the_configured_one(request_chain_overrides_the_configured_one())]
#[case::null_request_chain_overrides_the_configured_one(
    null_request_chain_overrides_the_configured_one()
)]
#[case::fallback_flags_reach_the_launch(fallback_flags_reach_the_launch())]
#[case::content_policy_trigger_is_unwrapped(content_policy_trigger_is_unwrapped())]
#[case::non_mid_stream_failure_raises_without_a_launch(
    non_mid_stream_failure_raises_without_a_launch()
)]
#[case::generic_terminal_event_is_sniffed(generic_terminal_event_is_sniffed())]
#[case::queued_lifecycle_event_is_held(queued_lifecycle_event_is_held())]
#[case::wrong_input_type_is_typed(wrong_input_type_is_typed())]
#[case::metadata_bucket_type_is_typed(metadata_bucket_type_is_typed())]
#[case::usage_overflow_is_typed(usage_overflow_is_typed())]
#[case::first_attempt_identity_is_kept(first_attempt_identity_is_kept())]
#[case::bridged_chunk_usage_is_combined(bridged_chunk_usage_is_combined())]
#[case::usage_combines_on_failed_and_incomplete_terminals(
    usage_combines_on_failed_and_incomplete_terminals()
)]
#[case::configured_chains_reach_the_launch(configured_chains_reach_the_launch())]
#[tokio::test]
async fn responses_stream_fallback_behaviors<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}
