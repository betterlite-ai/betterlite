use std::sync::Arc;

use betterlite_models::decisions::Json;
use rstest::rstest;

use super::support::{GROUP, Harness, VIDEO, harness, lock, text};
use super::{executor, video_request};
use crate::call_wrapper::state::LoggingHandle;
use crate::rag_query_call::pipeline::tests::logging_handle;
use crate::router_call_contract::GenericRequest;
use crate::router_completion::tests::logging_handle::{handle_counts, request_handles};
use crate::router_completion::types::RouterError;
use crate::router_generic::ports::MessagesAttempt;

// generic_call with the video request and the given handle, then its retry and a fallback hop through the walk's attempt
async fn walk_three_attempts(test_harness: &Harness, logging: Option<LoggingHandle>) {
    test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args: video_request(),
            logging,
            caller: None,
        })
        .await
        .expect("the first attempt answers");
    let run = lock(&test_harness.fakes.fallbacks.runs)[0].run.clone();
    let attempt = Arc::clone(&lock(&test_harness.fakes.fallbacks.runs)[0].attempt);
    attempt
        .call(run.request.clone())
        .await
        .expect("the retried attempt answers");
    let mut hop = run.request;
    hop.insert(String::from("model"), text("video-backup"));
    attempt.call(hop).await.expect("the fallback hop answers");
}

#[tokio::test]
async fn logging_handle_reaches_the_first_attempt_its_retry_and_a_fallback_hop() {
    let test_harness = harness();
    let handle = logging_handle();
    walk_three_attempts(&test_harness, Some(handle.clone())).await;
    let seen = request_handles(&lock(&test_harness.fakes.executor.calls));
    assert_eq!(handle_counts(&seen, &handle), (3, 0));
}

#[tokio::test]
async fn logging_handle_stays_none_when_the_call_was_given_none() {
    let test_harness = harness();
    walk_three_attempts(&test_harness, None).await;
    let seen = request_handles(&lock(&test_harness.fakes.executor.calls));
    assert_eq!(handle_counts(&seen, &logging_handle()), (0, 3));
}

#[tokio::test]
async fn logging_handle_reaches_the_passthrough_call_after_a_failed_selection() {
    let test_harness = harness();
    *lock(&test_harness.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let mut args = video_request();
    args.insert(
        String::from("passthrough_on_no_deployment"),
        Json::Bool(true),
    );
    let handle = logging_handle();
    test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args,
            logging: Some(handle.clone()),
            caller: None,
        })
        .await
        .expect("the passthrough call answers");
    let calls = lock(&test_harness.fakes.executor.calls);
    assert_eq!(calls[0].args.get("model"), Some(&text(GROUP)));
    let seen = request_handles(&calls);
    drop(calls);
    assert_eq!(handle_counts(&seen, &handle), (1, 0));
}

#[rstest]
#[case::given(true)]
#[case::none(false)]
#[tokio::test]
async fn walk_handle_is_the_attempts_own_handle_or_none(#[case] given: bool) {
    let test_harness = harness();
    let handle = logging_handle();
    test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args: video_request(),
            logging: given.then(|| handle.clone()),
            caller: None,
        })
        .await
        .expect("the first attempt answers");
    let attempt = Arc::clone(&lock(&test_harness.fakes.fallbacks.runs)[0].attempt);
    match attempt.logging() {
        Some(walked) => assert!(given && Arc::ptr_eq(&walked.state, &handle.state)),
        None => assert!(!given),
    }
}

// a messages call's walk attempt wraps the plain one and reports the same handle
#[rstest]
#[case::given(true)]
#[case::none(false)]
#[tokio::test]
async fn walk_handle_of_a_wrapped_attempt_is_the_plain_attempts_handle(#[case] given: bool) {
    let test_harness = harness();
    let handle = logging_handle();
    let messages = Arc::clone(&test_harness.fakes.attempt);
    let wrapped: Arc<dyn MessagesAttempt> = messages;
    test_harness
        .router
        .generic_call_with_fallbacks(
            executor(&test_harness),
            Some(wrapped),
            GenericRequest {
                call_type: String::from(VIDEO),
                args: video_request(),
                logging: given.then(|| handle.clone()),
                caller: None,
            },
        )
        .await
        .expect("the first attempt answers");
    let attempt = Arc::clone(&lock(&test_harness.fakes.fallbacks.runs)[0].attempt);
    match attempt.logging() {
        Some(walked) => assert!(given && Arc::ptr_eq(&walked.state, &handle.state)),
        None => assert!(!given),
    }
}
