use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;
use serde_json::Number;

use super::support::{
    Harness, deployment, executor_failure, lock, message, object, request, settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{AttemptScope, CallCounts, RouterError};
use crate::router_single_calls::AsyncCall;

#[tokio::test]
async fn text_selection_gets_the_real_prompt() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("once upon a time"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the text call answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(
        selections[0].messages,
        Json::List(vec![message("once upon a time")])
    );
    assert!(!selections[0].sync);
    drop(selections);
    let executor = harness.executor("atext_completion");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].call_type, "atext_completion");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(keys, ["model", "api_base", "prompt", "caching", "client"]);
    assert_eq!(calls[0].args.get("prompt"), Some(&text("once upon a time")));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(false)));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("text")]
    );
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_atext_completion"))
    );
}

#[tokio::test]
async fn text_success_counts_the_deployment_model() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("hi"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the text call answers");
    assert_eq!(
        harness.counts("gpt-3.5-turbo-instruct"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("text"), CallCounts::default());
}

#[tokio::test]
async fn text_failure_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    harness
        .executor("atext_completion")
        .fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("hi"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("text"),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(
        harness.counts("gpt-3.5-turbo-instruct"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 0,
        }
    );
}

#[tokio::test]
async fn text_selection_failure_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("hi"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("text"),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(
        harness.counts("gpt-3.5-turbo-instruct"),
        CallCounts::default()
    );
}

#[tokio::test]
async fn text_priority_goes_to_the_scheduler_without_it() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    let given = request(&[
        ("priority", Json::Number(Number::from(5_i64))),
        ("user", text("caller")),
    ]);
    let scope = AttemptScope::default();
    harness
        .calls
        .async_call("text", AsyncCall::TextCompletion("queued"), given, &scope)
        .await
        .expect("the queued call answers");
    assert_eq!(*lock(&harness.scheduler.priorities), vec![5_i64]);
    let scheduled = lock(&harness.scheduler.requests);
    assert_eq!(scheduled.len(), 1);
    assert_eq!(scheduled[0].get("priority"), None);
    assert_eq!(scheduled[0].get("model"), Some(&text("text")));
    assert_eq!(scheduled[0].get("prompt"), None);
    assert_eq!(scheduled[0].get("original_function"), None);
    assert_eq!(scheduled[0].get("user"), Some(&text("caller")));
    drop(scheduled);
    let executor = harness.executor("atext_completion");
    let calls = lock(&executor.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "atext_completion");
    assert_eq!(calls[0].args.get("prompt"), Some(&text("queued")));
    assert_eq!(
        harness.counts("gpt-3.5-turbo-instruct"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(*lock(&harness.fallbacks.updated), ["text"]);
}

#[tokio::test]
async fn text_null_priority_takes_the_fallback_walk() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    let given = request(&[("priority", Json::Null)]);
    harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("direct"),
            given,
            &AttemptScope::default(),
        )
        .await
        .expect("the direct call answers");
    assert!(lock(&harness.scheduler.priorities).is_empty());
    assert_eq!(lock(&harness.fallbacks.runs).len(), 1);
    assert_eq!(lock(&harness.executor("atext_completion").calls).len(), 1);
}

#[tokio::test]
async fn text_priority_of_the_wrong_type_is_an_error() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    let given = request(&[("priority", text("high"))]);
    let result = harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("hi"),
            given,
            &AttemptScope::default(),
        )
        .await;
    match result {
        Ok(_) => panic!("a text priority cannot schedule the call"),
        Err(error) => assert_eq!(error.to_string(), "the priority argument is not an integer"),
    }
    assert!(lock(&harness.scheduler.priorities).is_empty());
    assert!(lock(&harness.executor("atext_completion").calls).is_empty());
}

#[tokio::test]
async fn text_unknown_call_type_is_named() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &[],
    );
    let result = harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("hi"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    match result {
        Err(GenericError::UnknownCallType(name)) => assert_eq!(name, "atext_completion"),
        Ok(_) => panic!("no executor is registered"),
        Err(GenericError::Failed(_)) => panic!("the lookup fails before the call"),
    }
}

#[tokio::test]
async fn text_holds_the_deployment_slot() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("hi"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the text call answers");
    assert_eq!(*lock(&harness.clients.slots), vec![String::from("text")]);
    let executor = harness.executor("atext_completion");
    assert_eq!(*lock(&executor.released_at_call), vec![false]);
    assert!(harness.clients.released.load(Ordering::SeqCst));
}

// Router.atext_completion's failed pick still hands the walk the tier its pre-routing hook stamped
#[tokio::test]
async fn text_selection_failure_keeps_the_hooks_pick() {
    let harness = Harness::new(
        settings(),
        deployment("text", "gpt-3.5-turbo-instruct"),
        &["atext_completion"],
    );
    harness
        .calls
        .async_call(
            "text",
            AsyncCall::TextCompletion("once upon a time"),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the text call answers");
    let attempt = Arc::clone(&lock(&harness.fallbacks.attempts)[0]);
    let sent = lock(&harness.fallbacks.runs)[0].request.clone();
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    lock(&harness.routing.selection_pick).selection = Some(String::from("tier"));
    let Err(failure) = attempt.call_for_retry(sent).await else {
        panic!("the selection fails");
    };
    assert_eq!(failure.pre_routing.selection.as_deref(), Some("tier"));
    assert_eq!(failure.error.to_string(), "no deployment");
}
