use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, deployment, executor_failure, lock, object, request, settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{AttemptScope, CallCounts, RouterError};
use crate::router_single_calls::AsyncCall;

#[tokio::test]
async fn rerank_selection_gets_no_messages() {
    let harness = Harness::new(settings(), deployment("rerank", "rerank-v3"), &["arerank"]);
    harness
        .calls
        .async_call(
            "rerank",
            AsyncCall::Rerank,
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the rerank call answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].group, "rerank");
    assert_eq!(selections[0].messages, Json::Null);
    assert_eq!(selections[0].specific, None);
    assert!(!selections[0].sync);
    drop(selections);
    let executor = harness.executor("arerank");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].call_type, "arerank");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(keys, ["model", "api_base", "caching", "client"]);
    assert!(!calls[0].args.contains_key("input"));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(false)));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn rerank_success_counts_the_deployment_model_without_a_slot() {
    let harness = Harness::new(settings(), deployment("rerank", "rerank-v3"), &["arerank"]);
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .async_call(
            "rerank",
            AsyncCall::Rerank,
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the rerank call answers");
    assert_eq!(
        harness.counts("rerank-v3"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert!(lock(&harness.clients.slots).is_empty());
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("rerank")]
    );
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_arerank"))
    );
}

#[tokio::test]
async fn rerank_failure_counts_the_deployment_model() {
    let harness = Harness::new(settings(), deployment("rerank", "rerank-v3"), &["arerank"]);
    harness.executor("arerank").fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "rerank",
            AsyncCall::Rerank,
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("rerank-v3"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(harness.counts("rerank"), CallCounts::default());
}

#[tokio::test]
async fn rerank_selection_failure_counts_nothing() {
    let harness = Harness::new(settings(), deployment("rerank", "rerank-v3"), &["arerank"]);
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .async_call(
            "rerank",
            AsyncCall::Rerank,
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(harness.counts("rerank-v3"), CallCounts::default());
    assert_eq!(harness.counts("rerank"), CallCounts::default());
    assert_eq!(harness.counts(""), CallCounts::default());
}
