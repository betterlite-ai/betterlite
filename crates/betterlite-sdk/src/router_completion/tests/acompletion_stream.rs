use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, TakeoverRecord, chat_request, chat_stream, chunk, deployment, lock, message, settings,
    text,
};
use crate::call_wrapper::error::{CallError, plain_error};
use crate::router_completion::types::{AsyncAnswer, RouterStream};

#[tokio::test]
async fn acompletion_stream_hands_the_request_copy_and_slot_to_the_wrapper() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    lock(&harness.async_target.queue).push_back(Ok(chat_stream(vec![chunk("hi")])));
    let mut call = chat_request("group");
    call.insert(String::from("specific_deployment"), Json::Bool(true));
    let answer = harness
        .router
        .acompletion(call, None, None)
        .await
        .expect("the stream attempt answers");
    let AsyncAnswer::Stream(mut stream) = answer else {
        panic!("a chat stream is wrapped");
    };
    let takeovers = lock(&harness.streams.takeovers).clone();
    assert_eq!(takeovers.len(), 1);
    assert_takeover(&takeovers[0]);
    assert_eq!(
        *lock(&harness.clients.slot_requests),
        vec![String::from("group")]
    );
    assert!(!harness.clients.released.load(Ordering::SeqCst));
    assert_stream_items(&mut *stream).await;
    assert_eq!(*lock(&harness.compaction.begun), vec![String::from("chat")]);
    lock(&harness.async_target.queue).push_back(Ok(chat_stream(vec![chunk("again")])));
    takeovers[0]
        .attempt
        .call(takeovers[0].run.request.clone())
        .await
        .expect("the stream fallback attempt answers");
    assert_eq!(*lock(&harness.compaction.begun), vec![String::from("chat")]);
    assert_eq!(lock(&harness.compaction.calls).len(), 2);
}

fn assert_takeover(taken: &TakeoverRecord) {
    assert_eq!(taken.model, "dep-model");
    assert!(taken.provider.is_none());
    assert_eq!(taken.hidden.get("model_id"), Some(&text("dep-1")));
    assert_eq!(
        taken.hidden.get("api_base"),
        Some(&text("https://dep.example"))
    );
    assert_eq!(taken.run.request.get("model"), Some(&text("group")));
    assert_eq!(
        taken.run.request.get("original_function"),
        Some(&text("_acompletion"))
    );
    assert_eq!(
        taken.run.request.get("specific_deployment"),
        Some(&Json::Bool(true))
    );
    assert!(!taken.run.request.contains_key("api_base"));
    assert!(!taken.run.request.contains_key("caching"));
    assert!(taken.has_slot);
    assert_eq!(taken.messages, Json::List(vec![message("hi")]));
    assert_eq!(taken.chunks, vec![chunk("hi")]);
}

async fn assert_stream_items(stream: &mut dyn RouterStream) {
    let first = stream
        .next_chunk()
        .await
        .expect("the stream answers")
        .expect("the first chunk");
    assert_eq!(first, chunk("hi"));
    assert!(
        stream
            .next_chunk()
            .await
            .expect("the stream ends")
            .is_none()
    );
}

#[tokio::test]
async fn acompletion_stream_releases_the_slot_when_the_target_fails() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    lock(&harness.async_target.queue)
        .push_back(Err(CallError::from(plain_error("the provider is down"))));
    harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the provider fails");
    assert!(harness.clients.released.load(Ordering::SeqCst));
    assert!(lock(&harness.streams.takeovers).is_empty());
}

#[tokio::test]
async fn acompletion_stream_releases_the_slot_when_the_answer_is_blocked() {
    let harness = Harness::new(settings(), deployment("group", "dep-model"));
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness.routing.blocked.store(true, Ordering::SeqCst);
    harness
        .attempt(chat_request("group"))
        .await
        .err()
        .expect("the blocked answer fails");
    assert!(harness.clients.released.load(Ordering::SeqCst));
    assert!(lock(&harness.streams.takeovers).is_empty());
}
