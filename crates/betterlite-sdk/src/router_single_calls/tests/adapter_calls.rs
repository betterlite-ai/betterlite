use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, deployment, executor_failure, lock, message, object, request, settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{AttemptScope, CallCounts};
use crate::router_single_calls::AsyncCall;

#[tokio::test]
async fn adapter_selection_gets_the_default_text_message() {
    let harness = Harness::new(
        settings(),
        deployment("base", "ft:gpt-3.5-turbo:acme::adapter"),
        &["aadapter_completion"],
    );
    harness
        .calls
        .async_call(
            "base",
            AsyncCall::AdapterCompletion("adapter-7"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the adapter call answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert_eq!(
        selections[0].messages,
        Json::List(vec![message("default text")])
    );
    assert!(!selections[0].sync);
    drop(selections);
    let executor = harness.executor("aadapter_completion");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].call_type, "aadapter_completion");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(
        keys.join(","),
        "model,api_base,adapter_id,caching,client,metadata"
    );
    assert_eq!(calls[0].args.get("adapter_id"), Some(&text("adapter-7")));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(false)));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn adapter_skips_update_before_fallbacks_and_merges_model_group() {
    let harness = Harness::new(
        settings(),
        deployment("base", "ft:gpt-3.5-turbo:acme::adapter"),
        &["aadapter_completion"],
    );
    let metadata = Json::Object(object(&[("team", text("x"))]));
    harness
        .calls
        .async_call(
            "base",
            AsyncCall::AdapterCompletion("adapter-7"),
            request(&[("metadata", metadata)]),
            &AttemptScope::default(),
        )
        .await
        .expect("the adapter call answers");
    assert!(lock(&harness.fallbacks.updated).is_empty());
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs.len(), 1);
    let merged = Json::Object(object(&[
        ("team", text("x")),
        ("model_group", text("base")),
    ]));
    assert_eq!(runs[0].request.get("metadata"), Some(&merged));
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_aadapter_completion"))
    );
}

#[tokio::test]
async fn adapter_success_counts_the_deployment_model() {
    let harness = Harness::new(
        settings(),
        deployment("base", "ft:gpt-3.5-turbo:acme::adapter"),
        &["aadapter_completion"],
    );
    harness
        .calls
        .async_call(
            "base",
            AsyncCall::AdapterCompletion("adapter-7"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the adapter call answers");
    assert_eq!(
        harness.counts("ft:gpt-3.5-turbo:acme::adapter"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("base"), CallCounts::default());
}

#[tokio::test]
async fn adapter_failure_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("base", "ft:gpt-3.5-turbo:acme::adapter"),
        &["aadapter_completion"],
    );
    harness
        .executor("aadapter_completion")
        .fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "base",
            AsyncCall::AdapterCompletion("adapter-7"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("base"),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(
        harness.counts("ft:gpt-3.5-turbo:acme::adapter"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 0,
        }
    );
}

#[tokio::test]
async fn adapter_holds_the_deployment_slot() {
    let harness = Harness::new(
        settings(),
        deployment("base", "ft:gpt-3.5-turbo:acme::adapter"),
        &["aadapter_completion"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .async_call(
            "base",
            AsyncCall::AdapterCompletion("adapter-7"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the adapter call answers");
    assert_eq!(*lock(&harness.clients.slots), vec![String::from("base")]);
    let executor = harness.executor("aadapter_completion");
    assert_eq!(*lock(&executor.released_at_call), vec![false]);
    assert!(harness.clients.released.load(Ordering::SeqCst));
}
