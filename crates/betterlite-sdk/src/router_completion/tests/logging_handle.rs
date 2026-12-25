use std::sync::Arc;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, ScriptTarget, chat_request, chat_stream, chunk, deployment, lock, message, settings,
    settle, text,
};
use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::router_completion::types::AsyncAnswer;

// the target calls that ran on the request's own handle, and those that ran on none
fn handle_counts(target: &ScriptTarget, handle: &LoggingHandle) -> (usize, usize) {
    let seen = lock(&target.handles);
    let shared = seen
        .iter()
        .flatten()
        .filter(|held| Arc::ptr_eq(&held.state, &handle.state))
        .count();
    let without = seen.iter().filter(|held| held.is_none()).count();
    (shared, without)
}

#[tokio::test]
async fn logging_handle_reaches_the_first_attempt_and_the_retried_one() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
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
    assert_eq!(handle_counts(&harness.async_target, &handle), (2, 0));
}

#[tokio::test]
async fn logging_handle_is_forwarded_by_both_batch_helpers() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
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
    assert_eq!(handle_counts(&harness.async_target, &handle), (3, 0));
}

#[tokio::test]
async fn logging_handle_stays_off_the_silent_mirror() {
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("silent_model"), text("shadow"));
    let harness = Harness::new(settings(), picked);
    lock(&harness.routing.by_group)
        .insert(String::from("shadow"), deployment("shadow", "shadow-model"));
    let handle = logging_handle();
    harness
        .router
        .acompletion(chat_request("group"), Some(&handle), None)
        .await
        .expect("the primary call answers");
    settle().await;
    assert_eq!(handle_counts(&harness.async_target, &handle), (1, 1));
}

#[tokio::test]
async fn logging_handle_reaches_the_blocking_attempt() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let handle = logging_handle();
    harness
        .router
        .completion(chat_request("group"), Some(&handle), None)
        .await
        .expect("the blocking attempt answers");
    assert_eq!(handle_counts(&harness.sync_target, &handle), (1, 0));
}
