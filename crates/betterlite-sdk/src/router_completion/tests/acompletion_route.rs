use betterlite_models::decisions::Json;

use super::support::{Harness, chat_request, deployment, json, lock, object, settings, text};
use crate::router_completion::types::{AsyncAnswer, RouterService};

#[tokio::test]
async fn acompletion_route_prompt_management_returns_the_factory_answer() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.prompts.managed).push(String::from("prompt/group"));
    let mut call = chat_request("prompt/group");
    call.insert(String::from("stream"), Json::Bool(true));
    let answer = harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the factory answers");
    let AsyncAnswer::Response(body) = answer else {
        panic!("the factory returns a response");
    };
    let expected = object(&[("factory", Json::Bool(true))]);
    assert_eq!(*body, Json::Object(expected));
    let factory_requests = lock(&harness.prompts.factory_requests);
    assert_eq!(factory_requests.len(), 1);
    let sent = &factory_requests[0];
    assert_eq!(sent.get("model"), Some(&text("prompt/group")));
    assert_eq!(sent.get("stream"), Some(&Json::Bool(true)));
    assert_eq!(sent.get("original_function"), Some(&text("_acompletion")));
    assert!(sent.contains_key("messages"));
    drop(factory_requests);
    assert!(lock(&harness.fallbacks.runs).is_empty());
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("prompt/group")]
    );
    assert!(lock(&harness.metrics.services).is_empty());
}

#[tokio::test]
async fn acompletion_route_integer_priority_schedules_the_call() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("priority"), json("3"));
    let answer = harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the scheduled call answers");
    let AsyncAnswer::Response(body) = answer else {
        panic!("the provider answers with a response");
    };
    assert_eq!(
        *body,
        Json::Object(object(&[
            ("ok", Json::Bool(true)),
            (
                "_hidden_params",
                Json::Object(object(&[
                    ("model_id", text("dep-1")),
                    ("api_base", text("https://dep.example"))
                ]))
            )
        ]))
    );
    assert_eq!(*lock(&harness.scheduler.priorities), vec![3_i64]);
    let scheduled = lock(&harness.scheduler.requests).clone();
    assert_eq!(scheduled.len(), 1);
    assert!(!scheduled[0].contains_key("priority"));
    assert_eq!(lock(&harness.fallbacks.runs).len(), 1);
    assert_eq!(lock(&harness.async_target.seen).len(), 1);
    assert_eq!(
        *lock(&harness.metrics.services),
        vec![
            RouterService::AsyncGetAvailableDeployment,
            RouterService::ACompletion,
            RouterService::ACompletion,
        ]
    );
}

#[tokio::test]
async fn acompletion_route_default_priority_schedules_the_call_once() {
    let mut options = settings();
    options.default_priority = Some(7_i64);
    let harness = Harness::new(options, deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("priority"), Json::Null);
    harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the scheduled call answers");
    assert_eq!(*lock(&harness.scheduler.priorities), vec![7_i64]);
    let scheduled = lock(&harness.scheduler.requests).clone();
    assert_eq!(scheduled.len(), 1);
    assert!(!scheduled[0].contains_key("priority"));
    assert_eq!(lock(&harness.fallbacks.runs).len(), 1);
}

#[tokio::test]
async fn acompletion_route_absent_priority_runs_the_fallback_executor() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness
        .router
        .acompletion(chat_request("group"), None, None)
        .await
        .expect("the fallback executor answers");
    assert!(lock(&harness.scheduler.priorities).is_empty());
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].request.get("model"), Some(&text("group")));
    assert_eq!(runs[0].request.get("stream"), Some(&Json::Bool(false)));
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_acompletion"))
    );
    assert_eq!(runs[0].fallbacks, Json::Null);
    assert_eq!(runs[0].context_window_fallbacks, Json::Null);
}

#[tokio::test]
async fn acompletion_route_non_integer_priority_runs_the_fallback_executor() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("priority"), text("high"));
    harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the fallback executor answers");
    assert!(lock(&harness.scheduler.priorities).is_empty());
    assert_eq!(lock(&harness.fallbacks.runs).len(), 1);
}

#[tokio::test]
async fn acompletion_route_keeps_a_true_stream_flag() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let mut call = chat_request("group");
    call.insert(String::from("stream"), Json::Bool(true));
    harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the fallback executor answers");
    let seen = lock(&harness.async_target.seen);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].get("stream"), Some(&Json::Bool(true)));
}
