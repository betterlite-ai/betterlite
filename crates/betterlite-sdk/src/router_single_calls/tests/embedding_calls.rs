use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, Reply, deployment, executor_failure, lock, object, request, settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::DuplicateCallType;
use crate::router_completion::types::{AttemptScope, CallCounts, RouterError};
use crate::router_single_calls::{AsyncCall, BlockingCall};

#[tokio::test]
async fn embedding_attempt_builds_litellm_arguments_in_order() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    let input = Json::List(vec![text("one"), text("two")]);
    let caller = request(&[("user", text("caller"))]);
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(input.clone()),
            caller,
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].group, "embed");
    assert_eq!(selections[0].messages, input);
    assert_eq!(selections[0].specific, None);
    assert!(!selections[0].sync);
    drop(selections);
    assert_eq!(*lock(&harness.clients.updates), vec![String::from("embed")]);
    let executor = harness.executor("aembedding");
    let calls = lock(&executor.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "aembedding");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        ["model", "api_base", "input", "caching", "client", "user"]
    );
    assert_eq!(calls[0].args.get("model"), Some(&text("text-embedding-3")));
    assert_eq!(calls[0].args.get("input"), Some(&input));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(false)));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
    assert_eq!(calls[0].args.get("user"), Some(&text("caller")));
    assert!(!calls[0].args.contains_key("original_function"));
    drop(calls);
}

#[tokio::test]
async fn embedding_runs_update_before_fallbacks() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("embed")]
    );
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_aembedding"))
    );
}

#[tokio::test]
async fn embedding_success_counts_the_deployment_model() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    assert_eq!(
        harness.counts("text-embedding-3"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("embed"), CallCounts::default());
}

#[tokio::test]
async fn embedding_failure_stamps_the_retry_skip_id() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.executor("aembedding").fail_with(executor_failure());
    let model_info = Json::Object(object(&[("id", text("skip-me"))]));
    let given = request(&[("model_info", model_info)]);
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            given,
            &AttemptScope::default(),
        )
        .await;
    let Err(error) = result else {
        panic!("the failing executor answers an error");
    };
    match error {
        GenericError::Failed(failure) => {
            assert_eq!(
                failure.cause.to_string(),
                "the response_format argument is not a supported format"
            );
            assert_eq!(failure.failed_deployment_id.as_deref(), Some("skip-me"));
            assert_eq!(failure.retry_skip_deployment_id.as_deref(), Some("skip-me"));
        }
        GenericError::UnknownCallType(name) => panic!("unexpected call type {name}"),
    }
    assert_eq!(
        harness.counts("text-embedding-3"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
}

#[tokio::test]
async fn embedding_failure_without_model_info_keeps_the_error_untouched() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.executor("aembedding").fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    let Err(error) = result else {
        panic!("the failing executor answers an error");
    };
    match error {
        GenericError::Failed(failure) => {
            assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-failed"));
            assert_eq!(failure.retry_skip_deployment_id, None);
        }
        GenericError::UnknownCallType(name) => panic!("unexpected call type {name}"),
    }
}

#[tokio::test]
async fn embedding_failure_with_an_empty_deployment_id_stamps_nothing() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.executor("aembedding").fail_with(executor_failure());
    let model_info = Json::Object(object(&[("id", text(""))]));
    let given = request(&[("model_info", model_info)]);
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            given,
            &AttemptScope::default(),
        )
        .await;
    let Err(error) = result else {
        panic!("the failing executor answers an error");
    };
    match error {
        GenericError::Failed(failure) => assert_eq!(failure.retry_skip_deployment_id, None),
        GenericError::UnknownCallType(name) => panic!("unexpected call type {name}"),
    }
}

#[tokio::test]
async fn embedding_replaces_a_client_whose_key_differs_from_the_request_key() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    let cached = Json::Object(object(&[("api_key", text("cached"))]));
    *lock(&harness.clients.async_client) = cached;
    let given = request(&[("api_key", text("dynamic"))]);
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            given,
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    let executor = harness.executor("aembedding");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].args.get("client"), Some(&Json::Null));
}

#[tokio::test]
async fn embedding_keeps_a_client_whose_key_matches_the_request_key() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    let cached = Json::Object(object(&[("api_key", text("dynamic"))]));
    *lock(&harness.clients.async_client) = cached.clone();
    let given = request(&[("api_key", text("dynamic"))]);
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            given,
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    let executor = harness.executor("aembedding");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].args.get("client"), Some(&cached));
}

#[tokio::test]
async fn embedding_selection_failure_counts_nothing() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(harness.counts("text-embedding-3"), CallCounts::default());
    assert_eq!(harness.counts("embed"), CallCounts::default());
    assert_eq!(harness.counts(""), CallCounts::default());
    assert!(lock(&harness.executor("aembedding").calls).is_empty());
}

#[tokio::test]
async fn embedding_holds_and_releases_the_deployment_slot() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    assert_eq!(*lock(&harness.clients.slots), vec![String::from("embed")]);
    let executor = harness.executor("aembedding");
    assert_eq!(*lock(&executor.released_at_call), vec![false]);
    assert!(harness.clients.released.load(Ordering::SeqCst));
}

#[tokio::test]
async fn embedding_failure_releases_the_deployment_slot() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness.executor("aembedding").fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(*lock(&harness.clients.slots), vec![String::from("embed")]);
    assert!(harness.clients.released.load(Ordering::SeqCst));
}

#[tokio::test]
async fn embedding_does_not_run_the_sync_pre_call_check() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    *lock(&harness.checks.error) = Some(RouterError::from("the check refuses the deployment"));
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("an async call skips the sync pre-call check");
    assert!(lock(&harness.checks.checked).is_empty());
}

#[tokio::test]
async fn embedding_unknown_call_type_is_named() {
    let harness = Harness::new(settings(), deployment("embed", "text-embedding-3"), &[]);
    let async_result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match async_result {
        Err(GenericError::UnknownCallType(name)) => assert_eq!(name, "aembedding"),
        Ok(_) => panic!("no executor is registered"),
        Err(GenericError::Failed(_)) => panic!("the lookup fails before the call"),
    }
    let blocking_result = harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), request(&[]))
        .await;
    match blocking_result {
        Err(GenericError::UnknownCallType(name)) => assert_eq!(name, "embedding"),
        Ok(_) => panic!("no executor is registered"),
        Err(GenericError::Failed(_)) => panic!("the lookup fails before the call"),
    }
}

#[tokio::test]
async fn embedding_duplicate_call_type_is_rejected() {
    let result = Harness::build(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding", "embedding"],
    );
    match result {
        Err(DuplicateCallType(name)) => assert_eq!(name, "embedding"),
        Ok(_) => panic!("the second executor is refused"),
    }
}

#[tokio::test]
async fn embedding_bytes_answer_is_refused() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.executor("aembedding").reply_with(Reply::Bytes);
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match result {
        Ok(_) => panic!("bytes cannot cross a router answer"),
        Err(error) => assert_eq!(
            error.to_string(),
            "the aembedding call answered bytes, which a router answer cannot carry"
        ),
    }
}

#[tokio::test]
async fn embedding_stream_answer_is_refused() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.executor("aembedding").reply_with(Reply::Stream);
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match result {
        Ok(_) => panic!("a stream cannot cross a router answer"),
        Err(error) => assert_eq!(
            error.to_string(),
            "the aembedding call answered a stream, which a router answer cannot carry"
        ),
    }
}

#[tokio::test]
async fn embedding_http_answer_is_refused() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    harness.executor("aembedding").reply_with(Reply::Http);
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match result {
        Ok(_) => panic!("an http reply cannot cross a router answer"),
        Err(error) => assert_eq!(
            error.to_string(),
            "the aembedding call answered an http reply, which a router answer cannot carry"
        ),
    }
}

#[tokio::test]
async fn embedding_pops_the_specific_deployment() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    let given = request(&[("specific_deployment", text("dep-2"))]);
    harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            given,
            &AttemptScope::default(),
        )
        .await
        .expect("the embedding answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections[0].specific.as_deref(), Some("dep-2"));
    assert_eq!(selections[0].request.get("specific_deployment"), None);
    drop(selections);
    let executor = harness.executor("aembedding");
    let calls = lock(&executor.calls);
    assert!(!calls[0].args.contains_key("specific_deployment"));
    drop(calls);
}

#[tokio::test]
async fn embedding_update_before_fallbacks_failure_is_returned() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["aembedding"],
    );
    *lock(&harness.fallbacks.update_error) = Some(RouterError::from("bad fallback chain"));
    let result = harness
        .calls
        .async_call(
            "embed",
            AsyncCall::Embedding(text("hi")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match result {
        Ok(_) => panic!("the update runs before the fallback executor"),
        Err(error) => assert_eq!(error.to_string(), "bad fallback chain"),
    }
    assert!(lock(&harness.executor("aembedding").calls).is_empty());
    assert!(lock(&harness.fallbacks.runs).is_empty());
}
