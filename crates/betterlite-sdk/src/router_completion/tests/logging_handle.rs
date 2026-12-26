use std::sync::Arc;

use betterlite_models::decisions::Json;

use super::metadata::record_metadata;
use super::support::{
    Harness, chat_request, chat_stream, chunk, deployment, lock, message, settings, settle, text,
};
use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::router_call_contract::GenericRequest;
use crate::router_completion::types::AsyncAnswer;

// the target calls or metadata updates that ran on the request's own handle, and those that ran on none
pub(crate) fn handle_counts(
    seen: &[Option<LoggingHandle>],
    handle: &LoggingHandle,
) -> (usize, usize) {
    let shared = seen
        .iter()
        .flatten()
        .filter(|held| Arc::ptr_eq(&held.state, &handle.state))
        .count();
    let without = seen.iter().filter(|held| held.is_none()).count();
    (shared, without)
}

// the handle each generic executor call was given, in call order
pub(crate) fn request_handles(calls: &[GenericRequest]) -> Vec<Option<LoggingHandle>> {
    calls.iter().map(|call| call.logging.clone()).collect()
}

#[tokio::test]
async fn logging_handle_reaches_the_first_attempt_and_the_retried_one() {
    let mut harness = Harness::new(settings(), deployment("group", "dep-model"));
    let port = record_metadata(&mut harness);
    let handle = logging_handle();
    lock(&harness.async_target.queue).push_back(Ok(chat_stream(vec![chunk("hi")])));
    let answer = harness
        .router
        .acompletion(chat_request("group"), Some(&handle), None)
        .await
        .expect("the first attempt answers");
    assert!(matches!(answer, AsyncAnswer::Stream(_)));
    let takeover = lock(&harness.streams.takeovers)[0].clone();
    takeover
        .attempt
        .call(takeover.run.request.clone())
        .await
        .expect("the retried attempt answers");
    assert_eq!(
        handle_counts(&lock(&harness.async_target.handles), &handle),
        (2, 0)
    );
    assert_eq!(handle_counts(&lock(&port.handles), &handle), (2, 0));
}

#[tokio::test]
async fn logging_handle_is_forwarded_by_both_batch_helpers() {
    let mut harness = Harness::new(settings(), deployment("group", "dep-model"));
    let port = record_metadata(&mut harness);
    let handle = logging_handle();
    let mut lists = chat_request("group");
    lists.insert(
        String::from("messages"),
        Json::List(vec![
            Json::List(vec![message("a")]),
            Json::List(vec![message("b")]),
        ]),
    );
    let answers = harness
        .router
        .batch_one_model_multiple_requests(&lists, Some(&handle), None)
        .await
        .expect("the batch runs");
    assert!(answers.iter().all(Result::is_ok));
    harness
        .router
        .batch_fastest_response(&chat_request("group"), Some(&handle), None)
        .await
        .expect("the fastest call answers");
    assert_eq!(
        handle_counts(&lock(&harness.async_target.handles), &handle),
        (3, 0)
    );
    assert_eq!(handle_counts(&lock(&port.handles), &handle), (3, 0));
}

#[tokio::test]
async fn logging_handle_stays_off_the_silent_mirror() {
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("silent_model"), text("shadow"));
    let mut harness = Harness::new(settings(), picked);
    let port = record_metadata(&mut harness);
    lock(&harness.routing.by_group)
        .insert(String::from("shadow"), deployment("shadow", "shadow-model"));
    let handle = logging_handle();
    harness
        .router
        .acompletion(chat_request("group"), Some(&handle), None)
        .await
        .expect("the primary call answers");
    settle().await;
    assert_eq!(
        handle_counts(&lock(&harness.async_target.handles), &handle),
        (1, 1)
    );
    assert_eq!(handle_counts(&lock(&port.handles), &handle), (1, 1));
}

#[tokio::test]
async fn logging_handle_reaches_the_blocking_attempt() {
    let mut harness = Harness::new(settings(), deployment("group", "dep-model"));
    let port = record_metadata(&mut harness);
    let handle = logging_handle();
    harness
        .router
        .completion(chat_request("group"), Some(&handle), None)
        .await
        .expect("the blocking attempt answers");
    assert_eq!(
        handle_counts(&lock(&harness.sync_target.handles), &handle),
        (1, 0)
    );
    assert_eq!(handle_counts(&lock(&port.handles), &handle), (1, 0));
}
