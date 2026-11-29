use std::sync::atomic::Ordering;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;

use super::support::{
    Harness, bad_gateway, chat_request, chat_stream, chunk, deployment, lock, settings, text,
};
use crate::call_wrapper::error::CallError;
use crate::router_completion::types::{SyncAnswer, SyncChunkStream};

#[tokio::test]
async fn completion_wraps_a_chat_stream_with_the_sync_fallback() {
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("custom_llm_provider"), text("openai"));
    let harness = Harness::new(settings(), picked);
    lock(&harness.sync_target.queue).push_back(Ok(chat_stream(vec![chunk("one")])));
    let mut call = chat_request("group");
    call.insert(String::from("include_fallback_errors"), Json::Bool(true));
    let answer = harness
        .router
        .completion(call)
        .await
        .expect("the sync call answers");
    let SyncAnswer::Stream(mut stream) = answer else {
        panic!("a sync chat stream is wrapped");
    };
    assert_stream_items(&mut stream);
    assert_sync_arguments(&harness);
    assert_no_async_surface(&harness);
    let runs = lock(&harness.fallbacks.sync_runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_completion"))
    );
}

fn assert_stream_items(stream: &mut dyn SyncChunkStream) {
    assert_eq!(stream.model(), "dep-model");
    assert_eq!(stream.provider(), Some("openai"));
    let first = stream
        .next_chunk()
        .expect("the stream answers")
        .expect("the first chunk");
    assert_eq!(first, chunk("one"));
    assert!(stream.next_chunk().is_none());
}

fn assert_sync_arguments(harness: &Harness) {
    let seen = lock(&harness.sync_target.seen);
    assert_eq!(seen.len(), 1);
    let arguments = &seen[0];
    assert_eq!(arguments.get("model"), Some(&text("dep-model")));
    assert_eq!(arguments.get("client"), Some(&text("sync-client")));
    assert_eq!(arguments.get("caching"), Some(&Json::Bool(false)));
    assert_eq!(
        arguments.get("include_fallback_errors"),
        Some(&Json::Bool(true))
    );
    assert!(!arguments.contains_key("compacted"));
    drop(seen);
    assert_eq!(
        *lock(&harness.routing.sync_checks),
        vec![String::from("group")]
    );
}

fn assert_no_async_surface(harness: &Harness) {
    assert!(lock(&harness.router.counters).is_empty());
    assert!(lock(&harness.metrics.services).is_empty());
    assert!(lock(&harness.metrics.tracked).is_empty());
    assert!(lock(&harness.compaction.calls).is_empty());
    assert!(lock(&harness.scheduler.priorities).is_empty());
    assert!(lock(&harness.async_target.seen).is_empty());
}

#[tokio::test]
async fn completion_ignores_the_default_priority() {
    let mut options = settings();
    options.default_priority = Some(9_i64);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    harness
        .router
        .completion(chat_request("group"))
        .await
        .expect("the sync call answers");
    assert!(lock(&harness.scheduler.priorities).is_empty());
    assert_eq!(lock(&harness.fallbacks.sync_runs).len(), 1);
    assert!(lock(&harness.async_target.seen).is_empty());
}

#[tokio::test]
async fn completion_skips_the_pre_call_check_for_a_model_id() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.routing.model_ids).push(String::from("group"));
    harness
        .router
        .completion(chat_request("group"))
        .await
        .expect("the sync call answers");
    assert!(lock(&harness.routing.sync_checks).is_empty());
    assert!(lock(&harness.routing.checks).is_empty());
}

#[tokio::test]
async fn completion_attempt_stamps_an_error() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.sync_target.queue)
        .push_back(Err(CallError::from(bad_gateway("the provider is down"))));
    let error = harness
        .router
        .completion(chat_request("group"))
        .await
        .err()
        .expect("the sync call fails");
    assert!(matches!(error.class, ErrorClass::BadGateway(_)));
    assert_eq!(error.num_retries, Some(3));
    assert_eq!(*lock(&harness.stamps.stamped), vec![String::from("group")]);
    assert!(lock(&harness.router.counters).is_empty());
    assert!(lock(&harness.metrics.services).is_empty());
}

#[tokio::test]
async fn completion_blocks_a_blocked_response() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness.routing.blocked.store(true, Ordering::SeqCst);
    let error = harness
        .router
        .completion(chat_request("group"))
        .await
        .err()
        .expect("the blocked answer fails");
    let ErrorClass::ContentPolicyViolation(details) = &error.class else {
        panic!("a blocked answer raises the content policy error");
    };
    assert_eq!(details.message, "Response output was blocked.");
    assert_eq!(details.model.as_deref(), Some("group"));
    assert_eq!(details.provider.as_deref(), Some(""));
}
