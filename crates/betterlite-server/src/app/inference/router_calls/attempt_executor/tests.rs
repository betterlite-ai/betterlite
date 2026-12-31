#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};

use super::{
    EMBED_CONFIG, FakeEmbeddings, RouterCalls, assemble, completion_parts, installed, json_request,
    proxy_seam, sdk_call,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::chat_target::tests::{Delivery, delivery};

const EMBEDDING: &str = "aembedding";

// RouterCalls over the startup router, a failing aembedding stand-in in its list and a recording failure callback in the state's registry
fn failing_calls() -> (RouterCalls, Arc<FakeEmbeddings>, Arc<Delivery>) {
    let state = installed(EMBED_CONFIG);
    let seen = delivery(&state);
    let assembled = completion_parts(&state).unwrap();
    let stand_in = Arc::new(FakeEmbeddings {
        failure: Some(plain_error("embedding failed")),
        seen: Mutex::new(Vec::new()),
    });
    let listed: Arc<dyn GenericCallExecutor> = Arc::<FakeEmbeddings>::clone(&stand_in);
    let calls = assemble(
        &state,
        &proxy_seam(&state).unwrap(),
        assembled,
        vec![(String::from(EMBEDDING), listed)],
        sdk_call(&state),
    )
    .unwrap();
    (calls, stand_in, seen)
}

fn embedding(args: RequestMap, logging: Option<LoggingHandle>) -> GenericRequest {
    GenericRequest {
        call_type: String::from(EMBEDDING),
        args,
        logging,
        caller: None,
    }
}

fn routed() -> RequestMap {
    json_request(r#"{"model":"embed","input":["hi"]}"#)
}

fn stamped_id(handle: &LoggingHandle) -> Option<Json> {
    let state = handle.state.lock().unwrap();
    match state.litellm_params.get("model_info") {
        Some(Json::Object(info)) => info.get("id").cloned(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

fn embed_id(id: &str) -> Option<Json> {
    Some(Json::Text(id.to_owned()))
}

fn logged(seen: &Delivery) -> usize {
    seen.asynchronous.lock().unwrap().len()
}

#[tokio::test]
async fn a_failed_attempt_stamps_its_deployment_and_logs_once() {
    let (calls, stand_in, seen) = failing_calls();
    let handle = logging(0.0);
    let request = embedding(routed(), Some(handle.clone()));
    let Err(error) = calls.generic.generic_call(request).await else {
        panic!("the stand-in failed this attempt");
    };
    assert_eq!(class_message(&error.class()), "embedding failed");
    assert_eq!(stand_in.seen.lock().unwrap().len(), 1);
    assert_eq!(stamped_id(&handle), embed_id("embed-one"));
    assert_eq!(logged(&seen), 1);
    let model = handle.state.lock().unwrap().model.clone();
    assert!(model.contains("text-embedding-3-small"), "{model}");
}

#[tokio::test]
async fn a_retry_on_the_same_handle_stamps_its_deployment_and_logs_nothing_more() {
    let (calls, stand_in, seen) = failing_calls();
    let handle = logging(0.0);
    let first = embedding(routed(), Some(handle.clone()));
    let Err(_) = calls.generic.generic_call(first).await else {
        panic!("the stand-in failed the first attempt");
    };
    let mut retried = stand_in.seen.lock().unwrap()[0].clone();
    let other = json_request(r#"{"id":"embed-two"}"#);
    retried.insert(String::from("model_info"), Json::Object(other));
    let wrapped = calls.call_types.executors.executor(EMBEDDING).unwrap();
    let Err(_) = wrapped.call(embedding(retried, Some(handle.clone()))).await else {
        panic!("the stand-in failed the retry");
    };
    assert_eq!(stand_in.seen.lock().unwrap().len(), 2);
    assert_eq!(stamped_id(&handle), embed_id("embed-two"));
    assert_eq!(logged(&seen), 1);
}

#[tokio::test]
async fn a_request_without_a_handle_reaches_its_executor_and_logs_nothing() {
    let (calls, stand_in, seen) = failing_calls();
    let Err(_) = calls.generic.generic_call(embedding(routed(), None)).await else {
        panic!("the stand-in failed this attempt");
    };
    let sent = stand_in.seen.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains_key("model_info"), "{sent:?}");
    assert_eq!(logged(&seen), 0);
}

#[tokio::test]
async fn a_stamp_that_fails_never_reaches_the_executor() {
    let (calls, stand_in, seen) = failing_calls();
    let handle = logging(0.0);
    let wrapped = calls.call_types.executors.executor(EMBEDDING).unwrap();
    let args = json_request(r#"{"model":true,"input":["hi"]}"#);
    let Err(error) = wrapped.call(embedding(args, Some(handle.clone()))).await else {
        panic!("a model that is no text was stamped");
    };
    assert_eq!(
        class_message(&error.class()),
        "the model value must be a string"
    );
    assert!(stand_in.seen.lock().unwrap().is_empty());
    assert_eq!(logged(&seen), 0);
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}
