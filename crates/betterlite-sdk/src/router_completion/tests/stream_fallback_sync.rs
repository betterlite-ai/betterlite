use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::{
    Harness, bad_gateway, bad_request, chat_request, chunk, deployment, hidden_param, json, lock,
    message, mid_stream_error, object, settings, source, text, usage_chunk,
};
use crate::router_completion::stream_fallback::completion_stream_fallback;
use crate::router_completion::types::{AttemptScope, RouterError, SyncAnswer, SyncChunkStream};

#[tokio::test]
async fn stream_fallback_raises_the_original_when_fallbacks_are_disabled() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("disable_fallbacks"), Json::Bool(true));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        call,
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("the original error returns");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert_eq!(failure.to_string(), "upstream died");
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(next(&mut wrapper).is_none());
}

#[tokio::test]
async fn stream_fallback_reads_the_stamped_disable_flag() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(
        String::from("metadata"),
        Json::Object(object(&[("_disable_fallbacks", Json::Bool(true))])),
    );
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        call,
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("the stamped flag disables the fallback");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert_eq!(failure.to_string(), "upstream died");
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
    assert!(primary_closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn stream_fallback_reads_the_flag_in_the_litellm_bucket() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(
        String::from("litellm_metadata"),
        Json::Object(object(&[("_disable_fallbacks", Json::Bool(true))])),
    );
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        call,
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("the litellm bucket disables the fallback");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
}

#[test]
fn stream_fallback_reports_no_base_hidden_params_before_adoption() {
    let primary = source("dep-model", Vec::new());
    assert_eq!(primary.base_hidden_params(), None);
}

#[tokio::test]
async fn stream_fallback_commits_after_a_content_chunk() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let primary = source(
        "dep-model",
        vec![
            Ok(chunk("hi")),
            Err(mid_stream_error(bad_gateway("upstream died"), "", false)),
        ],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let first = next(&mut wrapper)
        .expect("the content chunk")
        .expect("the chunk arrives");
    assert_eq!(first, chunk("hi"));
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("the content commits the stream");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
}

#[tokio::test]
async fn stream_fallback_forwards_the_fallback_and_merges_usage() {
    let mut options = settings();
    options.fallbacks = Json::List(vec![text("alt")]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut fallback = source(
        "alt-model",
        vec![Ok(item_with_own_hidden()), Ok(chunk("second"))],
    );
    fallback.hidden = alt_hidden();
    let fallback_closed = Arc::clone(&fallback.closed);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![
            Ok(usage_chunk(2, 3)),
            Ok(usage_chunk(0, 0)),
            Err(mid_stream_error(bad_gateway("upstream died"), "", true)),
        ],
    );
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    assert_merged_item(&forward_primary_usage(&mut wrapper));
    assert_merged_hidden(&wrapper);
    let following = next(&mut wrapper)
        .expect("the second fallback item")
        .expect("it arrives");
    assert_eq!(following, chunk("second"));
    assert!(next(&mut wrapper).is_none());
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(fallback_closed.load(Ordering::SeqCst));
    assert_fallback_run(&harness);
    assert_helper_calls(
        &harness,
        &["partial_usage", "prepare_hidden", "combine_usage"],
    );
}

fn assert_helper_calls(harness: &Harness, expected: &[&str]) {
    let calls = lock(&harness.helpers.calls).clone();
    for name in expected {
        assert!(
            calls.iter().any(|call| call.as_str() == *name),
            "{name} is used"
        );
    }
}

fn assert_fallback_run(harness: &Harness) {
    let runs = lock(&harness.fallbacks.sync_runs).clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].fallbacks, Json::List(vec![text("alt")]));
    assert_eq!(runs[0].request.get("model"), Some(&text("group")));
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_completion"))
    );
    assert_eq!(
        runs[0].request.get("messages"),
        Some(&Json::List(vec![message("hi")]))
    );
    assert!(!runs[0].request.contains_key("fallbacks"));
}

fn alt_hidden() -> JsonObject {
    object(&[
        ("model_id", text("alt-dep")),
        (
            "additional_headers",
            Json::Object(object(&[("x-litellm-attempted-fallback", text("alt"))])),
        ),
    ])
}

fn item_with_own_hidden() -> Json {
    let mut item = usage_chunk(10, 5);
    let Json::Object(item_fields) = &mut item else {
        panic!("a chunk is an object");
    };
    item_fields.insert(
        String::from("_hidden_params"),
        Json::Object(object(&[
            ("model_id", text("own-dep")),
            (
                "additional_headers",
                Json::Object(object(&[("x-own", text("1"))])),
            ),
        ])),
    );
    item
}

fn next(wrapper: &mut dyn SyncChunkStream) -> Option<Result<Json, RouterError>> {
    wrapper.next_chunk()
}

fn forward_primary_usage(wrapper: &mut dyn SyncChunkStream) -> Json {
    let first = wrapper
        .next_chunk()
        .expect("the primary usage chunk")
        .expect("the usage chunk arrives");
    assert_eq!(first, usage_chunk(2, 3));
    let second = wrapper
        .next_chunk()
        .expect("the later primary chunk")
        .expect("the zero usage chunk arrives");
    assert_eq!(second, usage_chunk(0, 0));
    wrapper
        .next_chunk()
        .expect("the fallback item")
        .expect("the fallback answers")
}

fn assert_merged_item(merged: &Json) {
    let Json::Object(fields) = merged else {
        panic!("the merged item is an object");
    };
    let Some(Json::Object(usage)) = fields.get("usage") else {
        panic!("the merged item carries usage");
    };
    let expected = object(&[
        ("prompt_tokens", json("12")),
        ("completion_tokens", json("8")),
        ("total_tokens", json("20")),
    ]);
    assert_eq!(*usage, expected);
    let Some(Json::Object(item_hidden)) = fields.get("_hidden_params") else {
        panic!("the merged item carries hidden params");
    };
    assert_eq!(item_hidden.get("model_id"), Some(&text("alt-dep")));
    let Some(Json::Object(headers)) = item_hidden.get("additional_headers") else {
        panic!("the hidden params carry headers");
    };
    assert_eq!(headers.get("x-own"), Some(&text("1")));
    assert_eq!(
        headers.get("x-litellm-attempted-fallback"),
        Some(&text("alt"))
    );
}

fn assert_merged_hidden(wrapper: &dyn SyncChunkStream) {
    assert_eq!(
        wrapper.hidden_params().get("model_id"),
        Some(&text("alt-dep"))
    );
    let base = wrapper
        .base_hidden_params()
        .expect("the adopted base hidden params");
    assert_eq!(base.get("model_id"), Some(&text("alt-dep")));
    assert_eq!(base.get("response_cost"), Some(&Json::Null));
    assert_eq!(wrapper.model(), "dep-model");
    assert_eq!(wrapper.provider(), Some("openai"));
}

#[tokio::test]
async fn stream_fallback_prefers_the_requests_fallback_chain() {
    let mut options = settings();
    options.fallbacks = Json::List(vec![text("cfg")]);
    options.context_window_fallbacks = Json::List(vec![text("cfg-window")]);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let fallback = source("alt-model", Vec::new());
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let mut call = chat_request("group");
    call.insert(String::from("fallbacks"), Json::List(vec![text("req")]));
    call.insert(String::from("context_window_fallbacks"), Json::Null);
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        call,
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    assert!(next(&mut wrapper).is_none());
    let runs = lock(&harness.fallbacks.sync_runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].fallbacks, Json::List(vec![text("req")]));
    assert_eq!(runs[0].context_window_fallbacks, Json::Null);
    assert_eq!(runs[0].content_policy_fallbacks, Json::Null);
}

#[tokio::test]
async fn stream_fallback_yields_one_empty_item_for_a_non_stream_answer() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Response(Box::new(Json::Null))));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let empty = next(&mut wrapper)
        .expect("the empty item")
        .expect("the empty item arrives");
    assert_eq!(empty, Json::Null);
    assert!(next(&mut wrapper).is_none());
}

#[tokio::test]
async fn stream_fallback_raises_the_original_of_a_failing_fallback() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let failure = mid_stream_error(bad_request("bad fallback"), "", true);
    *lock(&harness.fallbacks.sync_answer) = Some(Err(failure));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let returned = next(&mut wrapper)
        .expect("the error item")
        .expect_err("the fallback's original error returns");
    assert!(matches!(returned.class, ErrorClass::BadRequest(_)));
    assert_eq!(returned.to_string(), "bad fallback");
}

#[tokio::test]
async fn stream_fallback_keeps_a_plain_error_with_an_original() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut failure = RouterError::from(bad_gateway("plain fallback"));
    failure.original = Some(Box::new(bad_request("inner fallback")));
    *lock(&harness.fallbacks.sync_answer) = Some(Err(failure));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let returned = next(&mut wrapper)
        .expect("the error item")
        .expect_err("a plain error stays as it is");
    assert!(matches!(returned.class, ErrorClass::BadGateway(_)));
    assert_eq!(returned.to_string(), "plain fallback");
}

#[tokio::test]
async fn stream_fallback_raises_a_direct_error() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let primary = source(
        "dep-model",
        vec![Err(RouterError::from(bad_gateway("upstream died")))],
    );
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("a non-fallback error returns");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
}

#[tokio::test]
async fn stream_fallback_forwards_a_late_error_without_generated_content() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let fallback = source("alt-model", vec![Ok(chunk("fallback"))]);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let role_only = chunk_with_delta(object(&[("role", text("assistant"))]));
    let primary = source(
        "dep-model",
        vec![
            Ok(role_only.clone()),
            Err(mid_stream_error(bad_gateway("upstream died"), "", false)),
        ],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let first = next(&mut wrapper)
        .expect("the role chunk")
        .expect("it arrives");
    assert_eq!(first, role_only);
    let forwarded = next(&mut wrapper)
        .expect("the fallback item")
        .expect("the fallback answers");
    assert_eq!(forwarded, chunk("fallback"));
    assert_eq!(lock(&harness.fallbacks.sync_runs).len(), 1);
}

#[tokio::test]
async fn stream_fallback_forwards_a_pre_first_error_that_reports_content() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let fallback = source("alt-model", vec![Ok(chunk("fallback"))]);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "partial",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let forwarded = next(&mut wrapper)
        .expect("the fallback item")
        .expect("the fallback answers");
    assert_eq!(forwarded, chunk("fallback"));
    assert_eq!(lock(&harness.fallbacks.sync_runs).len(), 1);
}

#[tokio::test]
async fn stream_fallback_commits_when_the_error_reports_content() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "partial",
            false,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("reported content commits the stream");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
}

#[tokio::test]
async fn stream_fallback_commits_on_non_text_delta_content() {
    assert_delta_commits(object(&[("tool_calls", json("[\"call-1\"]"))]));
    assert_delta_commits(object(&[(
        "thinking_blocks",
        json("[{\"type\":\"thinking\"}]"),
    )]));
}

#[tokio::test]
async fn stream_fallback_ignores_output_the_delta_cannot_hold() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let fallback = source("alt-model", vec![Ok(chunk("fallback"))]);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![
            Ok(chunk_with_delta(object(&[(
                "audio",
                json("{\"id\":\"a-1\"}"),
            )]))),
            Err(mid_stream_error(bad_gateway("upstream died"), "", false)),
        ],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let first = next(&mut wrapper)
        .expect("the audio chunk")
        .expect("it arrives");
    assert!(matches!(&first, Json::Object(_)));
    let forwarded = next(&mut wrapper)
        .expect("the fallback item")
        .expect("audio is not committed output (docs/deviations/B311.yaml)");
    assert_eq!(forwarded, chunk("fallback"));
    assert_eq!(lock(&harness.fallbacks.sync_runs).len(), 1);
}

fn assert_delta_commits(delta: JsonObject) {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let primary = source(
        "dep-model",
        vec![
            Ok(chunk_with_delta(delta)),
            Err(mid_stream_error(bad_gateway("upstream died"), "", false)),
        ],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let first = next(&mut wrapper)
        .expect("the delta chunk")
        .expect("it arrives");
    assert!(matches!(&first, Json::Object(_)));
    let failure = next(&mut wrapper)
        .expect("the error item")
        .expect_err("the delta commits the stream");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
}

fn chunk_with_delta(delta: JsonObject) -> Json {
    let choice = object(&[
        ("index", json("0")),
        ("delta", Json::Object(delta)),
        ("finish_reason", Json::Null),
    ]);
    Json::Object(object(&[(
        "choices",
        Json::List(vec![Json::Object(choice)]),
    )]))
}

#[tokio::test]
async fn stream_fallback_readopts_the_fallback_hidden_on_its_first_item() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut fallback = source("alt-model", vec![Ok(item_with_own_hidden())]);
    fallback.hidden = alt_hidden();
    fallback.hidden_after_first = Some(object(&[("model_id", text("late-dep"))]));
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![Err(mid_stream_error(
            bad_gateway("upstream died"),
            "",
            true,
        ))],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    let item = next(&mut wrapper)
        .expect("the fallback item")
        .expect("it arrives");
    assert_eq!(hidden_param(&item, "model_id"), Some(text("late-dep")));
    assert_eq!(
        wrapper.hidden_params().get("model_id"),
        Some(&text("late-dep"))
    );
    let base = wrapper
        .base_hidden_params()
        .expect("the readopted base hidden params");
    assert_eq!(base.get("model_id"), Some(&text("late-dep")));
    assert_eq!(base.get("response_cost"), Some(&Json::Null));
}

#[tokio::test]
async fn stream_fallback_close_closes_the_primary() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let primary = source("dep-model", vec![Ok(chunk("one")), Ok(chunk("two"))]);
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    wrapper.close();
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(next(&mut wrapper).is_none());
}

#[tokio::test]
async fn stream_fallback_keeps_a_zero_count_before_a_later_one() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let fallback = source("alt-model", vec![Ok(usage_chunk(10, 5))]);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![
            Ok(usage_chunk(0, 0)),
            Ok(usage_chunk(5, 7)),
            Err(mid_stream_error(bad_gateway("upstream died"), "", true)),
        ],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    assert_eq!(consume(next(&mut wrapper)), usage_chunk(0, 0));
    assert_eq!(consume(next(&mut wrapper)), usage_chunk(5, 7));
    let merged = next(&mut wrapper)
        .expect("the fallback item")
        .expect("it arrives");
    assert_usage(&merged, 15, 12);
}

fn consume(item: Option<Result<Json, RouterError>>) -> Json {
    item.expect("the stream answers")
        .expect("the chunk arrives")
}

fn assert_usage(item: &Json, prompt: u64, completion: u64) {
    let Json::Object(fields) = item else {
        panic!("the merged item is an object");
    };
    let Some(Json::Object(usage)) = fields.get("usage") else {
        panic!("the merged item carries usage");
    };
    let expected = object(&[
        ("prompt_tokens", number(prompt)),
        ("completion_tokens", number(completion)),
        ("total_tokens", number(prompt.saturating_add(completion))),
    ]);
    assert_eq!(*usage, expected);
}

#[tokio::test]
async fn stream_fallback_merges_token_details() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let fallback = source("alt-model", vec![Ok(usage_with_details(10, 5, 10, 5))]);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![
            Ok(usage_with_details(2, 3, 2, 1)),
            Err(mid_stream_error(bad_gateway("upstream died"), "", true)),
        ],
    );
    let mut wrapper = completion_stream_fallback(
        &harness.router,
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
        AttemptScope::default(),
    );
    assert_eq!(consume(next(&mut wrapper)), usage_with_details(2, 3, 2, 1));
    let merged = next(&mut wrapper)
        .expect("the fallback item")
        .expect("it arrives");
    let expected = object(&[
        ("prompt_tokens", json("12")),
        ("completion_tokens", json("8")),
        ("total_tokens", json("20")),
        (
            "prompt_tokens_details",
            Json::Object(object(&[("cached_tokens", json("12"))])),
        ),
        (
            "completion_tokens_details",
            Json::Object(object(&[("reasoning_tokens", json("6"))])),
        ),
    ]);
    assert_item_usage(&merged, &expected);
}

fn usage_with_details(prompt: u64, completion: u64, cached: u64, reasoning: u64) -> Json {
    let prompt_details = Json::Object(object(&[("cached_tokens", number(cached))]));
    let completion_details = Json::Object(object(&[("reasoning_tokens", number(reasoning))]));
    let usage = object(&[
        ("prompt_tokens", number(prompt)),
        ("completion_tokens", number(completion)),
        ("total_tokens", number(prompt.saturating_add(completion))),
        ("prompt_tokens_details", prompt_details),
        ("completion_tokens_details", completion_details),
    ]);
    Json::Object(object(&[("usage", Json::Object(usage))]))
}

fn number(value: u64) -> Json {
    json(&value.to_string())
}

fn assert_item_usage(item: &Json, expected: &JsonObject) {
    let Json::Object(fields) = item else {
        panic!("the merged item is an object");
    };
    let Some(Json::Object(usage)) = fields.get("usage") else {
        panic!("the merged item carries usage");
    };
    assert_eq!(usage, expected);
}
