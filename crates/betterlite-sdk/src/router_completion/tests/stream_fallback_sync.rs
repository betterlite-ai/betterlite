use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::{
    Harness, bad_gateway, bad_request, chat_request, chunk, deployment, json, lock, message,
    mid_stream_error, object, settings, source, text, usage_chunk,
};
use crate::router_completion::types::{RouterError, SyncAnswer, SyncChunkStream};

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
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        call,
        Json::List(vec![message("hi")]),
    );
    let failure = wrapper
        .next_chunk()
        .expect("the error item")
        .expect_err("the original error returns");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert_eq!(failure.to_string(), "upstream died");
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(wrapper.next_chunk().is_none());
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
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
    );
    let first = wrapper
        .next_chunk()
        .expect("the content chunk")
        .expect("the chunk arrives");
    assert_eq!(first, chunk("hi"));
    let failure = wrapper
        .next_chunk()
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
    let mut fallback = source("alt-model", vec![Ok(item_with_own_hidden())]);
    fallback.hidden = alt_hidden();
    let fallback_closed = Arc::clone(&fallback.closed);
    *lock(&harness.fallbacks.sync_answer) = Some(Ok(SyncAnswer::Stream(Box::new(fallback))));
    let primary = source(
        "dep-model",
        vec![
            Ok(usage_chunk(2, 3)),
            Err(mid_stream_error(bad_gateway("upstream died"), "", true)),
        ],
    );
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
    );
    assert_merged_item(&forward_primary_usage(&mut wrapper));
    assert_merged_hidden(&wrapper);
    assert!(wrapper.next_chunk().is_none());
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(fallback_closed.load(Ordering::SeqCst));
    let runs = lock(&harness.fallbacks.sync_runs);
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

fn forward_primary_usage(wrapper: &mut dyn SyncChunkStream) -> Json {
    let first = wrapper
        .next_chunk()
        .expect("the primary usage chunk")
        .expect("the usage chunk arrives");
    assert_eq!(first, usage_chunk(2, 3));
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
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        call,
        Json::List(vec![message("hi")]),
    );
    assert!(wrapper.next_chunk().is_none());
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
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
    );
    let empty = wrapper
        .next_chunk()
        .expect("the empty item")
        .expect("the empty item arrives");
    assert_eq!(empty, Json::Null);
    assert!(wrapper.next_chunk().is_none());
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
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
    );
    let failure = wrapper
        .next_chunk()
        .expect("the error item")
        .expect_err("the fallback's original error returns");
    assert!(matches!(failure.class, ErrorClass::BadRequest(_)));
    assert_eq!(failure.to_string(), "bad fallback");
}

#[tokio::test]
async fn stream_fallback_raises_a_direct_error() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let primary = source(
        "dep-model",
        vec![Err(RouterError::from(bad_gateway("upstream died")))],
    );
    let primary_closed = Arc::clone(&primary.closed);
    let mut wrapper = harness.router.completion_stream_fallback(
        Box::new(primary),
        chat_request("group"),
        Json::List(vec![message("hi")]),
    );
    let failure = wrapper
        .next_chunk()
        .expect("the error item")
        .expect_err("a non-fallback error returns");
    assert!(matches!(failure.class, ErrorClass::BadGateway(_)));
    assert!(primary_closed.load(Ordering::SeqCst));
    assert!(lock(&harness.fallbacks.sync_runs).is_empty());
}
