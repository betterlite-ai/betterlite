use std::time::Duration;

use betterlite_models::decisions::Json;
use rstest::rstest;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::support::{
    Harness, chat_request, counts, deployment, json, lock, message, model_of, object, settings,
    settle, text,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::router_completion::ATTEMPTED_TARGETS;
use crate::router_completion::support::specific_deployment_removed;
use crate::router_completion::types::{CallCounts, RouterService};

#[tokio::test]
async fn acompletion_attempt_builds_arguments_in_litellm_order() {
    let mut options = settings();
    options.cache_responses = true;
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("temperature"), json("0.9"));
    call.insert(String::from("reasoning_effort"), text("high"));
    call.insert(String::from("include_fallback_errors"), Json::Bool(true));
    call.insert(String::from("silent_model"), text("shadow"));
    call.insert(String::from("specific_deployment"), Json::Bool(true));
    // the fallback walk's attempted keys ride on the hop request for the router's own gates, never to the provider
    call.insert(
        String::from(ATTEMPTED_TARGETS),
        Json::List(vec![text("group")]),
    );
    harness.attempt(call).await.expect("the attempt answers");
    assert_argument_keys(&lock(&harness.async_target.seen));
    assert_reasoning_and_compaction(&harness);
    assert_attempt_hooks(&harness);
}

fn assert_argument_keys(seen: &[RequestMap]) {
    assert_eq!(seen.len(), 1);
    let arguments = &seen[0];
    let keys: Vec<String> = arguments.keys().cloned().collect();
    assert_eq!(
        keys,
        vec![
            String::from("model"),
            String::from("api_base"),
            String::from("messages"),
            String::from("caching"),
            String::from("client"),
            String::from("temperature"),
            String::from("compacted"),
        ]
    );
    assert_eq!(arguments.get("model"), Some(&text("dep-model")));
    assert_eq!(
        arguments.get("messages"),
        Some(&Json::List(vec![message("hi")]))
    );
    assert_eq!(arguments.get("caching"), Some(&Json::Bool(true)));
    assert_eq!(arguments.get("client"), Some(&text("async-client")));
    assert_eq!(arguments.get("temperature"), Some(&json("0.9")));
    assert!(!arguments.contains_key("silent_model"));
    assert!(!arguments.contains_key("include_fallback_errors"));
    assert!(!arguments.contains_key("specific_deployment"));
    assert!(!arguments.contains_key("reasoning_effort"));
    assert!(!arguments.contains_key(ATTEMPTED_TARGETS));
}

fn assert_reasoning_and_compaction(harness: &Harness) {
    let compaction = lock(&harness.compaction.calls);
    assert_eq!(compaction.len(), 1);
    assert_eq!(compaction[0].surface, "chat");
    assert!(!compaction[0].request.contains_key("silent_model"));
    assert!(
        !compaction[0]
            .request
            .contains_key("include_fallback_errors")
    );
    drop(compaction);
    let dropped = lock(&harness.reasoning.dropped);
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0].1, "group");
}

fn assert_attempt_hooks(harness: &Harness) {
    assert_eq!(
        *lock(&harness.routing.selections),
        vec![String::from("group")]
    );
    assert_eq!(*lock(&harness.routing.checks), vec![String::from("group")]);
    assert_eq!(*lock(&harness.clients.updates), vec![String::from("group")]);
    assert_eq!(
        *lock(&harness.metrics.services),
        vec![RouterService::AsyncGetAvailableDeployment]
    );
    assert_eq!(*lock(&harness.metrics.tracked), vec![String::from("group")]);
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
}

#[tokio::test]
async fn acompletion_attempt_starts_one_mirror_per_silent_target() {
    let mut picked = deployment("group", "dep-model");
    picked.litellm_params.insert(
        String::from("silent_model"),
        Json::List(vec![text("shadow-a"), text("shadow-b")]),
    );
    let harness = Harness::new(settings(), picked);
    *lock(&harness.fallbacks.async_reply) = Some(Json::Null);
    harness
        .attempt(chat_request("group"))
        .await
        .expect("the attempt answers");
    settle().await;
    assert_mirror_runs(&harness);
    assert_mirror_side_effects(&harness);
}

fn assert_mirror_runs(harness: &Harness) {
    let runs = lock(&harness.fallbacks.runs).clone();
    assert_eq!(runs.len(), 2);
    let mut models: Vec<String> = runs
        .iter()
        .filter_map(|run| model_of(&run.request).map(str::to_owned))
        .collect();
    models.sort();
    assert_eq!(
        models,
        vec![String::from("shadow-a"), String::from("shadow-b")]
    );
    assert!(runs.iter().all(|run| {
        run.request
            .get("messages")
            .is_some_and(|messages| *messages == Json::List(vec![message("hi")]))
    }));
}

fn assert_mirror_side_effects(harness: &Harness) {
    let mut updated = lock(&harness.fallbacks.updated).clone();
    updated.sort();
    assert_eq!(
        updated,
        vec![String::from("shadow-a"), String::from("shadow-b")]
    );
    let seen = lock(&harness.async_target.seen);
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].contains_key("silent_model"));
    drop(seen);
    assert!(
        lock(&harness.routing.deployment)
            .litellm_params
            .contains_key("silent_model")
    );
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
}

#[tokio::test]
async fn acompletion_attempt_returns_before_a_gated_mirror_answers() {
    let mut picked = deployment("group", "dep-model");
    picked
        .litellm_params
        .insert(String::from("silent_model"), text("shadow-a"));
    let harness = Harness::new(settings(), picked);
    *lock(&harness.fallbacks.async_reply) = Some(Json::Null);
    let (sender, receiver) = oneshot::channel();
    *lock(&harness.fallbacks.run_gate) = Some(receiver);
    timeout(
        Duration::from_secs(5),
        harness.attempt(chat_request("group")),
    )
    .await
    .expect("the attempt does not wait for the mirror")
    .expect("the attempt answers");
    assert!(lock(&harness.fallbacks.runs).is_empty());
    sender.send(()).expect("the gate opens");
    settle().await;
    let runs = lock(&harness.fallbacks.runs).clone();
    assert_eq!(runs.len(), 1);
    assert_eq!(model_of(&runs[0].request), Some("shadow-a"));
}

#[tokio::test]
async fn acompletion_attempt_nulls_a_client_for_a_mismatched_dynamic_key() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    *lock(&harness.clients.async_client_body) = Json::Object(object(&[("api_key", text("k1"))]));
    let mut call = chat_request("group");
    call.insert(String::from("api_key"), text("k2"));
    harness.attempt(call).await.expect("the attempt answers");
    let seen = lock(&harness.async_target.seen);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].get("client"), Some(&Json::Null));
}

#[tokio::test]
async fn acompletion_attempt_keeps_the_counters() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness
        .attempt(chat_request("group"))
        .await
        .expect("the first attempt answers");
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    lock(&harness.async_target.queue)
        .push_back(Err(CallError::from(plain_error("the provider is down"))));
    let error = harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the second attempt fails");
    assert_eq!(
        counts(&harness.router, "dep-model"),
        CallCounts {
            total: 2,
            success: 1,
            fail: 1,
        }
    );
    assert_eq!(error.num_retries, Some(3));
}

// specific_deployment is bool | None: True pins the group's deployment, False and None leave the pick open
#[rstest]
#[case::pinned(Some(Json::Bool(true)), Some("group"))]
#[case::open(Some(Json::Bool(false)), None)]
#[case::null(Some(Json::Null), None)]
#[case::absent(None, None)]
fn specific_deployment_true_pins_the_group(
    #[case] given: Option<Json>,
    #[case] pinned: Option<&str>,
) {
    let mut request = chat_request("group");
    if let Some(value) = given {
        request.insert(String::from("specific_deployment"), value);
    }
    let read = specific_deployment_removed(&mut request, "group").unwrap();
    assert_eq!(read.as_deref(), pinned);
    assert!(!request.contains_key("specific_deployment"));
}

#[test]
fn specific_deployment_of_another_type_names_the_field() {
    let mut request = chat_request("group");
    request.insert(String::from("specific_deployment"), text("dep-1"));
    let error = specific_deployment_removed(&mut request, "group").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("specific_deployment must be a boolean"),
        "{error}"
    );
}
