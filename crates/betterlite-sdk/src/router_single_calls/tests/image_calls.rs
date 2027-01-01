use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, deployment, executor_failure, lock, message, object, request, settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{AttemptScope, CallCounts, RouterError};
use crate::router_single_calls::AsyncCall;

#[tokio::test]
async fn image_selection_gets_the_fake_prompt_message() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the image call answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].group, "pictures");
    assert_eq!(selections[0].messages, Json::List(vec![message("prompt")]));
    assert_eq!(selections[0].specific, None);
    assert!(!selections[0].sync);
    drop(selections);
    let executor = harness.executor("aimage_generation");
    let calls = lock(&executor.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "aimage_generation");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(keys, ["model", "api_base", "prompt", "caching", "client"]);
    assert_eq!(calls[0].args.get("model"), Some(&text("dall-e-3")));
    assert_eq!(calls[0].args.get("prompt"), Some(&text("a cat")));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(false)));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn image_runs_update_before_fallbacks() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the image call answers");
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("pictures")]
    );
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_aimage_generation"))
    );
}

#[tokio::test]
async fn image_does_not_merge_the_model_group_into_metadata() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the image call answers");
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs[0].request.get("metadata"), None);
}

#[tokio::test]
async fn image_success_counts_the_deployment_model() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the image call answers");
    assert_eq!(
        harness.counts("dall-e-3"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("pictures"), CallCounts::default());
}

#[tokio::test]
async fn image_failure_counts_the_deployment_model() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    harness
        .executor("aimage_generation")
        .fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("dall-e-3"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(harness.counts("pictures"), CallCounts::default());
}

#[tokio::test]
async fn image_holds_the_deployment_slot() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the image call answers");
    assert_eq!(
        *lock(&harness.clients.slots),
        vec![String::from("pictures")]
    );
    let executor = harness.executor("aimage_generation");
    assert_eq!(*lock(&executor.released_at_call), vec![false]);
    assert!(harness.clients.released.load(Ordering::SeqCst));
}

#[tokio::test]
async fn image_selection_failure_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["aimage_generation"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .async_call(
            "pictures",
            AsyncCall::ImageGeneration("a cat"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("pictures"),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(harness.counts("dall-e-3"), CallCounts::default());
}
