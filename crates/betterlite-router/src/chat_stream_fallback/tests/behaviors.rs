use std::future::{Future, ready};

use betterlite_error::error::ErrorClass;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::stream::chunk::Delta;
use rstest::rstest;

use super::support::{
    FallbackPlan, GeneratedDelta, MODEL, Outcome, PROVIDER, Scene, Stream, bad_request, busy,
    chunk, content_delta, delta_of, empty_thinking_delta, empty_tool_delta, failure,
    fallback_headers, fallback_hidden, fallback_stream, generated_delta, headers, hidden_item,
    hidden_of, internal_server, item, object, raised, rate_limit, reasoning_delta, responses_event,
    responses_usage, role_delta, run, terminal_event, text, usage, usage_chunk, usage_of,
    without_choices,
};
use crate::chat_stream_fallback::adoption::Streamed;
use crate::chat_stream_fallback::error::ChatStreamFallbackError;
use crate::chat_stream_fallback::ports::Launch;
use crate::chat_stream_fallback::responses_usage::partial_responses_usage;
use crate::fallback_attempts::error::FallbackError;
use crate::model_catalog_lookup::alias::{AliasMap, AliasTarget};

// The first attempt most fallback cases start from: a role chunk the commit check ignores, then a 429.
fn failing_after_role() -> Stream {
    Stream::new(object(&[]), None).serving(vec![
        Ok(item(chunk(role_delta("assistant"), None))),
        Err(busy()),
    ])
}

// The first attempt that fails before serving anything, with the text its wrapper had already written.
fn failing_immediately(class: ErrorClass, generated: &str) -> Stream {
    let raised = failure(class, generated, false);
    Stream::new(object(&[]), None).serving(vec![Err(raised)])
}

async fn collecting_fallback_outcome(fallback: Stream) -> Outcome {
    let plan = FallbackPlan::Stream(Box::new(fallback));
    run(Scene::new(failing_after_role(), Some(plan))).await
}

async fn usage_fallback_outcome(primary: Stream) -> Outcome {
    let fallback = fallback_stream().serving(vec![Ok(item(chunk(
        content_delta("fallback text"),
        Some(usage(2, 3, 5)),
    )))]);
    run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback))),
    ))
    .await
}

fn both_closed(outcome: &Outcome) {
    assert_eq!(outcome.closes, ["primary", "slot", "primary", "fallback"]);
}

fn late_repoint() -> (JsonObject, Option<AdditionalHeaders>) {
    let late_hidden = object(&[
        ("model_id", text("dep-late")),
        (
            "additional_headers",
            Json::Object(object(&[("x-late", text("1"))])),
        ),
    ]);
    let late_headers = Some(headers(&[("x-reply", "late")]));
    (late_hidden, late_headers)
}

// The first attempt hands over its delta to the fallback stream, then fails before any output commits.
async fn after_delta(delta: Delta) -> Outcome {
    let primary =
        Stream::new(object(&[]), None).serving(vec![Ok(item(chunk(delta, None))), Err(busy())]);
    run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await
}

pub(super) async fn role_only_then_falls_back() {
    let outcome = after_delta(role_delta("assistant")).await;
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(delta_of(&outcome.events[0]).content, None);
    assert_eq!(
        delta_of(&outcome.events[1]).content.as_deref(),
        Some("fallback text")
    );
    assert!(outcome.error.is_none());
    assert_eq!(outcome.closes, ["primary", "slot", "primary", "fallback"]);
}

pub(super) async fn generated_text_commits() {
    let outcome = after_delta(content_delta("partial")).await;
    assert_eq!(outcome.events.len(), 1);
    assert_eq!(raised(&outcome), &rate_limit("busy"));
    assert_eq!(outcome.closes, ["primary", "slot", "primary"]);
    assert!(outcome.launches.is_empty());
}

pub(super) async fn content_alone_commits() {
    let primary = failing_immediately(rate_limit("busy"), "tokens already written");
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    assert!(outcome.events.is_empty());
    assert_eq!(raised(&outcome), &rate_limit("busy"));
    assert_eq!(outcome.closes, ["primary", "slot", "primary"]);
}

pub(super) async fn reasoning_content_commits() {
    let outcome = after_delta(reasoning_delta("thinking")).await;
    assert_eq!(raised(&outcome), &rate_limit("busy"));
}

pub(super) async fn tool_call_delta_commits() {
    let outcome = after_delta(generated_delta(GeneratedDelta::Tool("{}"))).await;
    assert_eq!(raised(&outcome), &rate_limit("busy"));
    assert!(outcome.launches.is_empty());
}

pub(super) async fn function_call_delta_commits() {
    let outcome = after_delta(generated_delta(GeneratedDelta::Function("{}"))).await;
    assert_eq!(raised(&outcome), &rate_limit("busy"));
}

pub(super) async fn thinking_block_delta_commits() {
    let outcome = after_delta(generated_delta(GeneratedDelta::Thinking("thought"))).await;
    assert_eq!(raised(&outcome), &rate_limit("busy"));
}

pub(super) async fn empty_deltas_do_not_commit() {
    let primary = Stream::new(object(&[]), None).serving(vec![
        Ok(item(chunk(empty_tool_delta(), None))),
        Ok(item(chunk(empty_thinking_delta(), None))),
        Ok(item(without_choices(Delta::default()))),
        Err(busy()),
    ]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    assert_eq!(outcome.events.len(), 4);
    assert_eq!(
        delta_of(&outcome.events[3]).content.as_deref(),
        Some("fallback text")
    );
    assert!(outcome.error.is_none());
}

pub(super) async fn pre_first_chunk_never_commits() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(failure(
        rate_limit("busy"),
        "text",
        true,
    ))]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    assert_eq!(outcome.events.len(), 1);
    assert_eq!(
        delta_of(&outcome.events[0]).content.as_deref(),
        Some("fallback text")
    );
    assert!(outcome.error.is_none());
}

pub(super) async fn fallback_adopts_identity() {
    let primary_hidden = object(&[
        ("model_id", text("dep-primary")),
        (
            "additional_headers",
            Json::Object(object(&[("x-primary", text("1"))])),
        ),
    ]);
    let primary = Stream::new(primary_hidden, Some(headers(&[("x-reply", "primary")])))
        .serving(vec![Err(busy())]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    ))
    .await;
    assert!(outcome.adopted);
    assert_eq!(outcome.model, MODEL);
    assert_eq!(outcome.provider.as_deref(), Some(PROVIDER));
    assert_eq!(outcome.hidden, fallback_hidden());
    let mut base = fallback_hidden();
    base.insert(String::from("response_cost"), Json::Null);
    assert_eq!(outcome.base_hidden, Some(base));
    assert_eq!(outcome.headers, Some(fallback_headers()));
}

pub(super) async fn empty_hidden_keeps_identity() {
    let primary_hidden = object(&[("model_id", text("dep-primary"))]);
    let primary = Stream::new(primary_hidden, Some(headers(&[("x-reply", "primary")])))
        .serving(vec![Err(busy())]);
    let fallback = Stream::new(object(&[]), None)
        .serving(vec![Ok(item(chunk(content_delta("fallback text"), None)))]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback))),
    ))
    .await;
    assert!(outcome.adopted);
    assert_eq!(outcome.hidden, object(&[("model_id", text("dep-primary"))]));
    assert_eq!(outcome.base_hidden, None);
    assert_eq!(outcome.headers, None);
}

pub(super) async fn non_dict_headers_are_empty() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let fallback = Stream::new(
        object(&[
            ("model_id", text("dep-fallback")),
            ("additional_headers", text("raw")),
        ]),
        Some(fallback_headers()),
    )
    .serving(vec![Ok(item(chunk(content_delta("fallback text"), None)))]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback))),
    ))
    .await;
    assert_eq!(
        outcome.hidden,
        object(&[
            ("model_id", text("dep-fallback")),
            ("additional_headers", Json::Object(JsonObject::new())),
        ])
    );
}

pub(super) async fn item_hidden_params_merge() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let item_hidden = object(&[
        ("item_key", text("v")),
        ("model_id", text("dep-item")),
        (
            "additional_headers",
            Json::Object(object(&[("x-item", text("i"))])),
        ),
    ]);
    let fallback = Stream::new(fallback_hidden(), Some(fallback_headers())).serving(vec![Ok(
        hidden_item(chunk(content_delta("fallback text"), None), item_hidden),
    )]);
    let outcome = run(Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback))),
    ))
    .await;
    let merged = hidden_of(&outcome.events[0]).expect("the item carries hidden params");
    assert_eq!(
        merged,
        &object(&[
            ("item_key", text("v")),
            ("model_id", text("dep-fallback")),
            (
                "additional_headers",
                Json::Object(object(&[("x-item", text("i")), ("x-fallback", text("1")),])),
            ),
        ])
    );
}

pub(super) async fn repointed_fallback_readopts() {
    let (late_hidden, late_headers) = late_repoint();
    let fallback = Stream::new(fallback_hidden(), Some(fallback_headers()))
        .repointing(late_hidden.clone(), late_headers.clone())
        .serving(vec![
            Ok(hidden_item(
                chunk(content_delta("first"), None),
                object(&[]),
            )),
            Ok(hidden_item(
                chunk(content_delta("second"), None),
                object(&[]),
            )),
        ]);
    let outcome = collecting_fallback_outcome(fallback).await;
    assert_eq!(outcome.hidden, late_hidden);
    assert_eq!(outcome.headers, late_headers);
    assert_eq!(outcome.events.len(), 3);
    assert_eq!(
        hidden_of(&outcome.events[1]).expect("the first fallback item carries hidden params"),
        &late_hidden
    );
    assert_eq!(
        hidden_of(&outcome.events[2]).expect("the second fallback item carries hidden params"),
        &late_hidden
    );
}

pub(super) async fn replacement_usage_combines() {
    let primary =
        Stream::new(object(&[]), None).serving(vec![Ok(item(usage_chunk(10, 5, 15))), Err(busy())]);
    let outcome = usage_fallback_outcome(primary).await;
    assert_eq!(usage_of(&outcome.events[1]), Some(&usage(12, 8, 20)));
}

pub(super) async fn fallback_usage_without_partial() {
    let outcome = usage_fallback_outcome(failing_after_role()).await;
    assert_eq!(usage_of(&outcome.events[1]), Some(&usage(2, 3, 5)));
}

pub(super) async fn fallback_without_usage() {
    let outcome = after_delta(role_delta("assistant")).await;
    assert_eq!(usage_of(&outcome.events[1]), None);
}

pub(super) async fn non_streaming_yields_empty() {
    let primary =
        Stream::new(object(&[("model_id", text("dep-primary"))]), None).serving(vec![Err(busy())]);
    let outcome = run(Scene::new(primary, Some(FallbackPlan::NonStreaming))).await;
    assert_eq!(outcome.events, vec![Streamed::Empty]);
    assert!(!outcome.adopted);
    assert_eq!(outcome.hidden, object(&[("model_id", text("dep-primary"))]));
    assert_eq!(outcome.closes, ["primary", "slot", "primary"]);
    assert_eq!(outcome.launches.len(), 1);
}

pub(super) async fn fallback_end_closes_both() {
    let fallback = Stream::new(fallback_hidden(), Some(fallback_headers()));
    let outcome = collecting_fallback_outcome(fallback).await;
    assert_eq!(outcome.events.len(), 1);
    assert!(outcome.error.is_none());
    assert!(outcome.adopted);
    both_closed(&outcome);
}

pub(super) async fn launcher_failure_raises() {
    let plan = FallbackPlan::Fails(failure(internal_server("no deployment left"), "", false));
    let outcome = run(Scene::new(failing_after_role(), Some(plan))).await;
    assert_eq!(raised(&outcome), &internal_server("no deployment left"));
    assert!(!outcome.adopted);
    assert_eq!(outcome.closes, ["primary", "slot", "primary"]);
}

pub(super) async fn fallback_failure_raises() {
    let fallback = Stream::new(fallback_hidden(), Some(fallback_headers())).serving(vec![
        Ok(item(chunk(content_delta("fallback text"), None))),
        Err(failure(internal_server("fallback broke"), "", false)),
    ]);
    let outcome = collecting_fallback_outcome(fallback).await;
    assert_eq!(outcome.events.len(), 2);
    assert_eq!(raised(&outcome), &internal_server("fallback broke"));
    both_closed(&outcome);
}

pub(super) async fn preparation_failure_typed() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let mut scene = Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    );
    scene.kwargs.insert(String::from("metadata"), text("raw"));
    let outcome = run(scene).await;
    let Some(ChatStreamFallbackError::Preparation(FallbackError::InvalidField { field, .. })) =
        outcome.error.as_ref()
    else {
        panic!("a metadata bucket that is not an object is a typed preparation error");
    };
    assert_eq!(field, "metadata");
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary", "slot", "primary"]);
}

pub(super) async fn plain_failure_raises() {
    let primary = failing_immediately(bad_request("bad request"), "");
    let plan = FallbackPlan::Stream(Box::new(fallback_stream()));
    let outcome = run(Scene::new(primary, Some(plan))).await;
    let Some(ChatStreamFallbackError::Raised { class }) = outcome.error.as_ref() else {
        panic!("a plain 4xx raises itself, never a mid-stream fallback");
    };
    assert_eq!(class, &bad_request("bad request"));
    assert!(outcome.launches.is_empty());
    assert_eq!(outcome.closes, ["primary", "slot"]);
}

fn messages() -> Json {
    Json::List(vec![Json::Object(object(&[
        ("role", text("user")),
        ("content", text("hi")),
    ]))])
}

fn launches(outcome: &Outcome) -> &Launch {
    outcome.launches.first().expect("one launch")
}

pub(super) async fn launch_carries_kwargs() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let mut scene = Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    );
    scene.messages = messages();
    scene.kwargs.insert(
        String::from("fallbacks"),
        Json::List(vec![text("fallback-b")]),
    );
    scene
        .kwargs
        .insert(String::from("include_fallback_errors"), Json::Bool(true));
    scene.kwargs.insert(
        String::from("metadata"),
        Json::Object(object(&[("_disable_fallbacks", Json::Bool(true))])),
    );
    scene.aliases = AliasMap::from([(
        String::from(MODEL),
        AliasTarget::Name(String::from("target")),
    )]);
    let outcome = run(scene).await;
    let launch = launches(&outcome);
    assert_eq!(launch.model_group, MODEL);
    assert_eq!(launch.fallbacks, Json::List(vec![text("fallback-b")]));
    assert!(launch.include_fallback_errors);
    assert!(launch.disable_fallbacks);
    assert_eq!(launch.failure, failure(rate_limit("busy"), "", false).class);
    assert_eq!(launch.kwargs.get("messages"), Some(&messages()));
    assert_eq!(
        launch.kwargs.get("original_function"),
        Some(&text("_acompletion"))
    );
    let Some(Json::Object(metadata)) = launch.kwargs.get("metadata") else {
        panic!("the launch carries a metadata bucket");
    };
    assert_eq!(metadata.get("model_group"), Some(&text(MODEL)));
    assert_eq!(metadata.get("model_group_alias"), Some(&text(MODEL)));
}

pub(super) async fn configured_chains_reach() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let mut scene = Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    );
    let configured = Json::List(vec![text("fallback-c")]);
    scene.fallbacks = configured.clone();
    let outcome = run(scene).await;
    let launch = launches(&outcome);
    assert_eq!(launch.fallbacks, configured);
    assert_eq!(launch.context_window_fallbacks, Json::Null);
    assert_eq!(launch.content_policy_fallbacks, Json::Null);
    assert!(!launch.disable_fallbacks);
    assert!(!launch.include_fallback_errors);
}

pub(super) async fn null_chain_overrides() {
    let primary = Stream::new(object(&[]), None).serving(vec![Err(busy())]);
    let mut scene = Scene::new(
        primary,
        Some(FallbackPlan::Stream(Box::new(fallback_stream()))),
    );
    scene.fallbacks = Json::List(vec![text("fallback-c")]);
    scene.kwargs.insert(String::from("fallbacks"), Json::Null);
    let outcome = run(scene).await;
    assert_eq!(launches(&outcome).fallbacks, Json::Null);
}

// _extract_partial_responses_usage: the bridge iterator's collected chunks carry the failed stream's counts.
pub(super) fn responses_usage_from_bridge_chunks() {
    let chunks = vec![usage_chunk(10, 5, 15)];
    let usage = partial_responses_usage(&chunks, None).expect("the collected chunks report usage");
    assert_eq!(usage, responses_usage(10, 5, 15));
}

// The native iterator's terminal event already carries usage under the Responses names.
pub(super) fn responses_usage_from_terminal_event() {
    let completed = terminal_event("response.completed", 2, 3, 5);
    let usage =
        partial_responses_usage(&[], Some(&completed)).expect("the terminal event reports usage");
    assert_eq!(usage, responses_usage(2, 3, 5));
}

// Chunks that never reported usage let the terminal event answer instead.
pub(super) fn responses_usage_terminal_after_unusable_chunks() {
    let chunks = vec![chunk(content_delta("partial text"), None)];
    let failed = terminal_event("response.failed", 4, 0, 4);
    assert_eq!(
        partial_responses_usage(&chunks, Some(&failed)),
        Some(responses_usage(4, 0, 4))
    );
}

// No source with usage leaves the count unrecoverable.
pub(super) fn responses_usage_unrecoverable() {
    assert_eq!(partial_responses_usage(&[], None), None);
    assert_eq!(
        partial_responses_usage(&[chunk(content_delta("text"), None)], None),
        None
    );
    let created = responses_event(r#"{"type":"response.created"}"#);
    assert_eq!(partial_responses_usage(&[], Some(&created)), None);
    let generic = responses_event(r#"{"type":"response.output_text.delta","delta":"hi"}"#);
    assert_eq!(partial_responses_usage(&[], Some(&generic)), None);
}

#[rstest]
#[case::role_only_then_falls_back(role_only_then_falls_back())]
#[case::generated_text_commits(generated_text_commits())]
#[case::content_alone_commits(content_alone_commits())]
#[case::reasoning_content_commits(reasoning_content_commits())]
#[case::tool_call_delta_commits(tool_call_delta_commits())]
#[case::function_call_delta_commits(function_call_delta_commits())]
#[case::thinking_block_delta_commits(thinking_block_delta_commits())]
#[case::empty_deltas_do_not_commit(empty_deltas_do_not_commit())]
#[case::pre_first_chunk_never_commits(pre_first_chunk_never_commits())]
#[case::fallback_adopts_identity(fallback_adopts_identity())]
#[case::empty_hidden_keeps_identity(empty_hidden_keeps_identity())]
#[case::non_dict_headers_are_empty(non_dict_headers_are_empty())]
#[case::item_hidden_params_merge(item_hidden_params_merge())]
#[case::repointed_fallback_readopts(repointed_fallback_readopts())]
#[case::replacement_usage_combines(replacement_usage_combines())]
#[case::fallback_usage_without_partial(fallback_usage_without_partial())]
#[case::fallback_without_usage(fallback_without_usage())]
#[case::non_streaming_yields_empty(non_streaming_yields_empty())]
#[case::fallback_end_closes_both(fallback_end_closes_both())]
#[case::launcher_failure_raises(launcher_failure_raises())]
#[case::fallback_failure_raises(fallback_failure_raises())]
#[case::preparation_failure_typed(preparation_failure_typed())]
#[case::plain_failure_raises(plain_failure_raises())]
#[case::launch_carries_kwargs(launch_carries_kwargs())]
#[case::configured_chains_reach(configured_chains_reach())]
#[case::null_chain_overrides(null_chain_overrides())]
#[case::responses_usage_from_bridge_chunks({ responses_usage_from_bridge_chunks(); ready(()) })]
#[case::responses_usage_from_terminal_event({ responses_usage_from_terminal_event(); ready(()) })]
#[case::responses_usage_terminal_after_unusable_chunks({
    responses_usage_terminal_after_unusable_chunks();
    ready(())
})]
#[case::responses_usage_unrecoverable({ responses_usage_unrecoverable(); ready(()) })]
#[tokio::test]
async fn chat_stream_fallback_behaviors<Fut>(#[case] case: Fut)
where
    Fut: Future<Output = ()>,
{
    case.await;
}
