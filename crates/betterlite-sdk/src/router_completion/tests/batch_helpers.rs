use std::time::Duration;

use betterlite_models::decisions::Json;
use tokio::time::timeout;

use super::support::{
    Harness, chat_request, chunk, deployment, hidden_param, lock, message, model_of, object,
    settings, text,
};
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::router_completion::types::AsyncAnswer;

#[tokio::test]
async fn batch_one_model_multiple_requests_keeps_order_and_errors() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    let body = Json::Object(object(&[("first", Json::Bool(true))]));
    lock(&harness.async_target.queue).push_back(Ok(CallOutcome::Response(body)));
    lock(&harness.async_target.queue)
        .push_back(Err(CallError::from(plain_error("the provider is down"))));
    let mut call = chat_request("group");
    call.insert(
        String::from("messages"),
        Json::List(vec![
            Json::List(vec![message("a")]),
            Json::List(vec![message("b")]),
        ]),
    );
    let results = harness
        .router
        .batch_one_model_multiple_requests(&call, None, None)
        .await
        .expect("the batch runs");
    assert_eq!(results.len(), 2);
    let Ok(AsyncAnswer::Response(answer)) = &results[0] else {
        panic!("the first call answers");
    };
    assert_eq!(
        answer.as_ref(),
        &Json::Object(object(&[
            ("first", Json::Bool(true)),
            (
                "_hidden_params",
                Json::Object(object(&[
                    ("model_id", text("dep-1")),
                    ("api_base", text("https://dep.example"))
                ]))
            )
        ]))
    );
    let Err(error) = &results[1] else {
        panic!("the second call fails");
    };
    assert_eq!(error.to_string(), "the provider is down");
    assert_batch_messages(&harness);
}

fn assert_batch_messages(harness: &Harness) {
    let seen = lock(&harness.async_target.seen);
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].get("messages"),
        Some(&Json::List(vec![message("a")]))
    );
    assert_eq!(
        seen[1].get("messages"),
        Some(&Json::List(vec![message("b")]))
    );
}

#[tokio::test]
async fn batch_fastest_response_returns_the_first_success() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.routing.by_group).insert(String::from("a"), deployment("a", "a-dep"));
    lock(&harness.routing.by_group).insert(String::from("b"), deployment("b", "b-dep"));
    lock(&harness.async_target.failures).insert(String::from("a-dep"));
    let mut call = chat_request("group");
    call.insert(String::from("model"), text("a, b"));
    let answer = harness
        .router
        .batch_fastest_response(&call, None, None)
        .await
        .expect("a model answers");
    let AsyncAnswer::Response(body) = answer else {
        panic!("the winner answers with a response");
    };
    assert_eq!(
        hidden_param(&body, "fastest_response_batch_completion"),
        Some(Json::Bool(true))
    );
    let seen = lock(&harness.async_target.seen).clone();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .any(|request| model_of(request) == Some("a-dep"))
    );
    assert!(
        seen.iter()
            .any(|request| model_of(request) == Some("b-dep"))
    );
}

#[tokio::test]
async fn batch_fastest_response_returns_while_one_model_hangs() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.routing.by_group).insert(String::from("a"), deployment("a", "a-dep"));
    lock(&harness.routing.by_group).insert(String::from("b"), deployment("b", "b-dep"));
    lock(&harness.async_target.hanging).insert(String::from("a-dep"));
    let mut call = chat_request("group");
    call.insert(String::from("model"), text("a, b"));
    let answer = timeout(
        Duration::from_secs(5),
        harness.router.batch_fastest_response(&call, None, None),
    )
    .await
    .expect("the hanging call is cancelled")
    .expect("the other model answers");
    let AsyncAnswer::Response(body) = answer else {
        panic!("the winner answers with a response");
    };
    assert_eq!(
        hidden_param(&body, "fastest_response_batch_completion"),
        Some(Json::Bool(true))
    );
    let seen = lock(&harness.async_target.seen).clone();
    assert!(
        seen.iter()
            .any(|request| model_of(request) == Some("b-dep"))
    );
}

#[tokio::test]
async fn batch_fastest_response_stamps_a_stream_winner() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.routing.by_group).insert(String::from("a"), deployment("a", "a-dep"));
    lock(&harness.routing.by_group).insert(String::from("b"), deployment("b", "b-dep"));
    lock(&harness.async_target.failures).insert(String::from("a-dep"));
    lock(&harness.async_target.streams).insert(
        String::from("b-dep"),
        vec![chunk("streamed"), chunk("later")],
    );
    let mut call = chat_request("group");
    call.insert(String::from("model"), text("a, b"));
    let answer = harness
        .router
        .batch_fastest_response(&call, None, None)
        .await
        .expect("a model answers");
    let AsyncAnswer::Stream(mut stream) = answer else {
        panic!("the winner answers with a stream");
    };
    assert_eq!(
        stream
            .hidden_params()
            .get("fastest_response_batch_completion"),
        Some(&Json::Bool(true))
    );
    let first = stream
        .next_chunk()
        .await
        .expect("the stream answers")
        .expect("the first chunk");
    assert_eq!(first, chunk("streamed"));
    stream.close().await;
    assert!(
        stream
            .next_chunk()
            .await
            .expect("the closed stream ends")
            .is_none()
    );
    assert_eq!(lock(&harness.streams.takeovers).len(), 1);
}

#[tokio::test]
async fn batch_fastest_response_reports_all_tasks_failed() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    lock(&harness.routing.by_group).insert(String::from("a"), deployment("a", "a-dep"));
    lock(&harness.routing.by_group).insert(String::from("b"), deployment("b", "b-dep"));
    lock(&harness.async_target.failures).insert(String::from("a-dep"));
    lock(&harness.async_target.failures).insert(String::from("b-dep"));
    let mut call = chat_request("group");
    call.insert(String::from("model"), text("a,b"));
    let error = harness
        .router
        .batch_fastest_response(&call, None, None)
        .await
        .err()
        .expect("every model fails");
    assert_eq!(error.to_string(), "All tasks failed");
}
