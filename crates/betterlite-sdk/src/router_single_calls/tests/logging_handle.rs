use std::sync::Arc;

use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;

use super::support::{Harness, deployment, lock, request, settings, text};
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::router_completion::tests::logging_handle::{handle_counts, request_handles};
use crate::router_completion::types::AttemptScope;
use crate::router_single_calls::AsyncCall;

fn embedding_harness() -> Harness {
    Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    )
}

#[tokio::test]
async fn logging_handle_reaches_the_first_attempt_its_retry_and_a_fallback_hop() {
    let harness = embedding_harness();
    let handle = logging_handle();
    let scope = AttemptScope {
        logging: Some(handle.clone()),
        caller: None,
    };
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &scope,
        )
        .await
        .expect("the first attempt answers");
    let run = lock(&harness.fallbacks.runs)[0].clone();
    let attempt = Arc::clone(&lock(&harness.fallbacks.attempts)[0]);
    attempt
        .call(run.request.clone())
        .await
        .expect("the retried attempt answers");
    let mut hop = run.request;
    hop.insert(String::from("model"), text("embed-backup"));
    attempt.call(hop).await.expect("the fallback hop answers");
    let seen = request_handles(&lock(&harness.executor("aembedding").calls));
    assert_eq!(handle_counts(&seen, &handle), (3, 0));
}

#[tokio::test]
async fn logging_handle_stays_none_when_the_call_was_given_none() {
    let harness = embedding_harness();
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the first attempt answers");
    let run = lock(&harness.fallbacks.runs)[0].clone();
    let attempt = Arc::clone(&lock(&harness.fallbacks.attempts)[0]);
    attempt
        .call(run.request)
        .await
        .expect("the retried attempt answers");
    let seen = request_handles(&lock(&harness.executor("aembedding").calls));
    assert_eq!(handle_counts(&seen, &logging_handle()), (0, 2));
}

#[tokio::test]
async fn logging_handle_reaches_a_queued_text_completion() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    let handle = logging_handle();
    let scope = AttemptScope {
        logging: Some(handle.clone()),
        caller: None,
    };
    let given = request(&[("priority", Json::Number(Number::from(5_i64)))]);
    harness
        .calls
        .async_call("text", AsyncCall::TextCompletion("queued"), given, &scope)
        .await
        .expect("the queued call answers");
    assert_eq!(*lock(&harness.scheduler.priorities), vec![5_i64]);
    let seen = request_handles(&lock(&harness.executor("atext_completion").calls));
    assert_eq!(handle_counts(&seen, &handle), (1, 0));
}

#[rstest]
#[case::given(true)]
#[case::none(false)]
#[tokio::test]
async fn walk_handle_is_the_attempts_own_handle_or_none(#[case] given: bool) {
    let harness = embedding_harness();
    let handle = logging_handle();
    let scope = AttemptScope {
        logging: given.then(|| handle.clone()),
        caller: None,
    };
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &scope,
        )
        .await
        .expect("the first attempt answers");
    let attempt = Arc::clone(&lock(&harness.fallbacks.attempts)[0]);
    match attempt.logging() {
        Some(walked) => assert!(given && Arc::ptr_eq(&walked.state, &handle.state)),
        None => assert!(!given),
    }
}
