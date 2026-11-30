use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;
use serde_json::Number;

use super::support::{
    Harness, deployment, deployment_with, lock, message, object, request, settings, sync_body, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{CallCounts, RouterError};
use crate::router_single_calls::BlockingCall;

#[tokio::test]
async fn blocking_embedding_uses_the_sync_selection_and_the_pre_call_check() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    let answer = harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), request(&[]))
        .await
        .expect("the embedding answers");
    let body = Json::Object(object(&[("ok", Json::Bool(true))]));
    assert_eq!(sync_body(answer), body);
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert!(selections[0].sync);
    assert_eq!(selections[0].messages, text("hi"));
    drop(selections);
    assert_eq!(*lock(&harness.checks.checked), vec![String::from("embed")]);
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("embed")]
    );
    let runs = lock(&harness.blocking.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_embedding"))
    );
    drop(runs);
    assert!(lock(&harness.fallbacks.runs).is_empty());
    assert!(lock(&harness.clients.slots).is_empty());
    assert_eq!(
        harness.counts("text-embedding-3"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
}

#[tokio::test]
async fn blocking_embedding_takes_the_sync_client() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding"],
    );
    harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), request(&[]))
        .await
        .expect("the embedding answers");
    let executor = harness.executor("embedding");
    let calls = lock(&executor.calls);
    let client = Json::Object(object(&[("name", text("sync-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn blocking_embedding_drops_a_client_whose_key_differs_from_the_request_key() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding"],
    );
    let cached = Json::Object(object(&[("api_key", text("cached"))]));
    *lock(&harness.clients.sync_client) = cached;
    let given = request(&[("api_key", text("dynamic"))]);
    harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), given)
        .await
        .expect("the embedding answers");
    let executor = harness.executor("embedding");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].args.get("client"), Some(&Json::Null));
}

#[tokio::test]
async fn blocking_embedding_keeps_a_client_whose_key_matches_the_request_key() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding"],
    );
    let cached = Json::Object(object(&[("api_key", text("dynamic"))]));
    *lock(&harness.clients.sync_client) = cached.clone();
    let given = request(&[("api_key", text("dynamic"))]);
    harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), given)
        .await
        .expect("the embedding answers");
    let executor = harness.executor("embedding");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].args.get("client"), Some(&cached));
}

#[tokio::test]
async fn blocking_embedding_pre_call_check_failure_counts_a_fail() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding"],
    );
    *lock(&harness.checks.error) = Some(RouterError::from("the deployment is over its limit"));
    let result = harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), request(&[]))
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("text-embedding-3"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
    assert!(lock(&harness.executor("embedding").calls).is_empty());
}

#[tokio::test]
async fn blocking_image_counts_every_call_under_the_empty_key() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["image_generation"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .blocking_call(
            "pictures",
            BlockingCall::ImageGeneration("a cat"),
            request(&[]),
        )
        .await
        .expect("the image call answers");
    let selections = lock(&harness.routing.selections);
    assert!(selections[0].sync);
    assert_eq!(selections[0].messages, Json::List(vec![message("prompt")]));
    drop(selections);
    assert_eq!(
        harness.counts(""),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("dall-e-3"), CallCounts::default());
    assert_eq!(harness.counts("pictures"), CallCounts::default());
    let runs = lock(&harness.blocking.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_image_generation"))
    );
    drop(runs);
    assert!(lock(&harness.fallbacks.updated).is_empty());
    assert!(lock(&harness.clients.slots).is_empty());
}

#[tokio::test]
async fn blocking_image_failure_counts_under_the_empty_key() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["image_generation"],
    );
    *lock(&harness.checks.error) = Some(RouterError::from("the deployment is over its limit"));
    let result = harness
        .calls
        .blocking_call(
            "pictures",
            BlockingCall::ImageGeneration("a cat"),
            request(&[]),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts(""),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
    assert!(lock(&harness.executor("image_generation").calls).is_empty());
}

#[tokio::test]
async fn blocking_image_selection_failure_counts_under_the_empty_key() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["image_generation"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .blocking_call(
            "pictures",
            BlockingCall::ImageGeneration("a cat"),
            request(&[]),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts(""),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
}

#[tokio::test]
async fn blocking_image_takes_the_async_client() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["image_generation"],
    );
    harness
        .calls
        .blocking_call(
            "pictures",
            BlockingCall::ImageGeneration("a cat"),
            request(&[]),
        )
        .await
        .expect("the image call answers");
    let executor = harness.executor("image_generation");
    let calls = lock(&executor.calls);
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn blocking_image_merges_the_model_group_into_metadata() {
    let harness = Harness::new(
        settings(),
        deployment("pictures", "dall-e-3"),
        &["image_generation"],
    );
    let metadata = Json::Object(object(&[("team", text("x"))]));
    harness
        .calls
        .blocking_call(
            "pictures",
            BlockingCall::ImageGeneration("a cat"),
            request(&[("metadata", metadata)]),
        )
        .await
        .expect("the image call answers");
    assert!(lock(&harness.fallbacks.updated).is_empty());
    let runs = lock(&harness.blocking.runs);
    let merged = Json::Object(object(&[
        ("team", text("x")),
        ("model_group", text("pictures")),
    ]));
    assert_eq!(runs[0].request.get("metadata"), Some(&merged));
}

#[tokio::test]
async fn blocking_text_completion_calls_the_executor_once_without_the_fallback_executor() {
    let mut configured = settings();
    configured.cache_responses = true;
    let harness = Harness::new(
        configured,
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), request(&[]))
        .await
        .expect("the text call answers");
    assert_text_selection(&harness);
    assert_text_arguments(&harness);
}

fn assert_text_selection(harness: &Harness) {
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert!(selections[0].sync);
    assert_eq!(selections[0].messages, Json::List(vec![message("hello")]));
    drop(selections);
    assert!(lock(&harness.blocking.runs).is_empty());
    assert!(lock(&harness.fallbacks.runs).is_empty());
    assert!(lock(&harness.fallbacks.updated).is_empty());
}

fn assert_text_arguments(harness: &Harness) {
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "text_completion");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "model",
            "api_base",
            "prompt",
            "caching",
            "num_retries",
            "metadata"
        ]
    );
    assert_eq!(calls[0].args.get("prompt"), Some(&text("hello")));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(true)));
    assert_eq!(
        calls[0].args.get("num_retries"),
        Some(&Json::Number(Number::from(0_i64)))
    );
    let metadata = Json::Object(object(&[("model_group", text("text"))]));
    assert_eq!(calls[0].args.get("metadata"), Some(&metadata));
    assert!(!calls[0].args.contains_key("client"));
    drop(calls);
}

#[tokio::test]
async fn blocking_text_completion_keeps_the_request_model_over_the_deployment_model() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), request(&[]))
        .await
        .expect("the text call answers");
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].args.get("model"), Some(&text("text")));
}

#[tokio::test]
async fn blocking_text_completion_fills_in_num_retries_from_the_request() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    harness.blocking.retries.store(7, Ordering::SeqCst);
    let given = request(&[("num_retries", Json::Number(Number::from(2_i64)))]);
    harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), given)
        .await
        .expect("the text call answers");
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    assert_eq!(
        calls[0].args.get("num_retries"),
        Some(&Json::Number(Number::from(2_i64)))
    );
}

#[tokio::test]
async fn blocking_text_completion_fills_in_num_retries_from_the_router() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    harness.blocking.retries.store(7, Ordering::SeqCst);
    harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), request(&[]))
        .await
        .expect("the text call answers");
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    assert_eq!(
        calls[0].args.get("num_retries"),
        Some(&Json::Number(Number::from(7_i64)))
    );
}

#[tokio::test]
async fn blocking_text_completion_rejects_a_num_retries_that_is_not_an_integer() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    let given = request(&[("num_retries", text("many"))]);
    let result = harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), given)
        .await;
    match result {
        Ok(_) => panic!("a text num_retries cannot be a string"),
        Err(error) => assert_eq!(
            error.to_string(),
            "the num_retries argument is not an integer"
        ),
    }
    assert!(lock(&harness.executor("text_completion").calls).is_empty());
    assert!(lock(&harness.routing.selections).is_empty());
}

#[tokio::test]
async fn blocking_text_completion_copies_a_router_default_only_when_missing() {
    let mut configured = settings();
    configured.default_litellm_params = object(&[
        ("temperature", Json::Number(Number::from(1_i64))),
        ("top_p", Json::Number(Number::from(1_i64))),
    ]);
    let harness = Harness::new(
        configured,
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    let given = request(&[("temperature", Json::Number(Number::from(9_i64)))]);
    harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), given)
        .await
        .expect("the text call answers");
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    assert_eq!(
        calls[0].args.get("temperature"),
        Some(&Json::Number(Number::from(9_i64)))
    );
    assert_eq!(
        calls[0].args.get("top_p"),
        Some(&Json::Number(Number::from(1_i64)))
    );
}

#[tokio::test]
async fn blocking_text_completion_merges_metadata_defaults() {
    let mut configured = settings();
    configured.default_litellm_params = object(&[(
        "metadata",
        Json::Object(object(&[
            ("team", text("default")),
            ("trace", Json::Bool(true)),
        ])),
    )]);
    let harness = Harness::new(
        configured,
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    let metadata = Json::Object(object(&[("team", text("caller")), ("user", text("u"))]));
    harness
        .calls
        .blocking_call(
            "text",
            BlockingCall::TextCompletion("hello"),
            request(&[("metadata", metadata)]),
        )
        .await
        .expect("the text call answers");
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    let merged = Json::Object(object(&[
        ("team", text("default")),
        ("trace", Json::Bool(true)),
        ("user", text("u")),
        ("model_group", text("text")),
    ]));
    assert_eq!(calls[0].args.get("metadata"), Some(&merged));
}

#[tokio::test]
async fn blocking_text_completion_rejects_metadata_that_is_not_an_object() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    let given = request(&[("metadata", text("not-a-map"))]);
    let result = harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), given)
        .await;
    match result {
        Ok(_) => panic!("metadata must be a map"),
        Err(error) => assert_eq!(error.to_string(), "the metadata value must be an object"),
    }
    assert!(lock(&harness.executor("text_completion").calls).is_empty());
}

#[tokio::test]
async fn blocking_text_completion_rejects_a_metadata_default_that_is_not_an_object() {
    let mut configured = settings();
    configured.default_litellm_params = object(&[("metadata", text("not-a-map"))]);
    let harness = Harness::new(
        configured,
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    let result = harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), request(&[]))
        .await;
    match result {
        Ok(_) => panic!("the metadata default must be a map"),
        Err(error) => assert_eq!(error.to_string(), "the metadata default must be an object"),
    }
    assert!(lock(&harness.executor("text_completion").calls).is_empty());
}

#[tokio::test]
async fn blocking_text_completion_pops_the_specific_deployment() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    let given = request(&[("specific_deployment", text("dep-2"))]);
    harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), given)
        .await
        .expect("the text call answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections[0].specific.as_deref(), Some("dep-2"));
    drop(selections);
    let executor = harness.executor("text_completion");
    let calls = lock(&executor.calls);
    assert!(!calls[0].args.contains_key("specific_deployment"));
    drop(calls);
}

#[tokio::test]
async fn blocking_text_completion_selection_failure_returns_the_error() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["text_completion"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), request(&[]))
        .await;
    match result {
        Ok(_) => panic!("no deployment answers"),
        Err(error) => assert_eq!(error.to_string(), "no deployment"),
    }
    assert!(lock(&harness.executor("text_completion").calls).is_empty());
}

#[tokio::test]
async fn blocking_embedding_selection_failure_counts_nothing() {
    let harness = Harness::new(
        settings(),
        deployment("embed", "text-embedding-3"),
        &["embedding"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .blocking_call("embed", BlockingCall::Embedding(text("hi")), request(&[]))
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(harness.counts("text-embedding-3"), CallCounts::default());
    assert_eq!(harness.counts("embed"), CallCounts::default());
    assert_eq!(harness.counts(""), CallCounts::default());
    assert!(lock(&harness.executor("embedding").calls).is_empty());
}

#[tokio::test]
async fn blocking_image_does_not_read_the_deployment_model() {
    let picked = deployment_with("pictures", &[("api_base", text("https://dep.example"))]);
    let harness = Harness::new(settings(), picked, &["image_generation"]);
    harness
        .calls
        .blocking_call(
            "pictures",
            BlockingCall::ImageGeneration("a cat"),
            request(&[]),
        )
        .await
        .expect("the image call answers");
    assert_eq!(
        harness.counts(""),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    let executor = harness.executor("image_generation");
    let calls = lock(&executor.calls);
    assert!(!calls[0].args.contains_key("model"));
    drop(calls);
}

#[tokio::test]
async fn blocking_text_completion_unknown_call_type_is_named() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &[],
    );
    let result = harness
        .calls
        .blocking_call("text", BlockingCall::TextCompletion("hello"), request(&[]))
        .await;
    match result {
        Err(GenericError::UnknownCallType(name)) => assert_eq!(name, "text_completion"),
        Ok(_) => panic!("no executor is registered"),
        Err(GenericError::Failed(_)) => panic!("the lookup fails before the call"),
    }
}
