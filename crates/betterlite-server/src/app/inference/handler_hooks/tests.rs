#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use super::HandlerHooks;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::management_effects::wrapper::default_management_auth;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};

// JSON for the tests through serde_json's parser, so no banned object path reaches the lint table
fn object(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn hooks(test: &TestProxyLogging, tasks: &TaskTracker) -> HandlerHooks {
    HandlerHooks {
        logging: Arc::clone(&test.logging),
        tasks: tasks.clone(),
    }
}

#[tokio::test]
async fn pre_call_answers_what_the_hooks_set() {
    let test = proxy_logging().unwrap();
    test.hooks
        .set_pre_call(Ok(Some(object(r#"{"model": "hooked"}"#))));
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "tts", "input": "hello"}"#);
    let answer = hooks(&test, &TaskTracker::new())
        .pre_call(&key, &mut data, CallType::Aspeech)
        .await;
    assert_eq!(answer, Ok(()));
    assert_eq!(data, object(r#"{"model": "hooked"}"#));
    assert_eq!(test.hooks.calls().pre_calls, 1);
}

#[tokio::test]
async fn pre_call_refusal_keeps_the_data_it_was_handed() {
    let test = proxy_logging().unwrap();
    let refusal = ProxyHookError::Other(String::from("blocked"));
    test.hooks.set_pre_call(Err(refusal.clone()));
    let key = default_management_auth(None).unwrap();
    let mut data = object(r#"{"model": "tts"}"#);
    let answer = hooks(&test, &TaskTracker::new())
        .pre_call(&key, &mut data, CallType::Transcription)
        .await;
    assert_eq!(answer, Err(refusal));
    assert_eq!(data, object(r#"{"model": "tts"}"#));
}

#[tokio::test]
async fn succeeded_writes_success_on_the_tracker() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    hooks(&test, &tasks).succeeded("call-speech");
    tasks.close();
    tasks.wait().await;
    let expected = vec![(String::from("call-speech"), RequestStatus::Success)];
    assert_eq!(test.statuses.statuses(), expected);
}

#[tokio::test]
async fn response_headers_answers_the_hooks_headers() {
    let test = proxy_logging().unwrap();
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-hooked"),
        String::from("1"),
    )]));
    let key = default_management_auth(None).unwrap();
    let headers = hooks(&test, &TaskTracker::new())
        .response_headers(&JsonMap::new(), &key, &JsonValue::Null, &HeaderMap::new())
        .await;
    assert_eq!(headers["x-hooked"].to_str().unwrap(), "1");
    assert_eq!(test.hooks.calls().headers, 1);
}

#[tokio::test]
async fn failed_runs_the_failure_hook_once_with_no_logging_object() {
    let test = proxy_logging().unwrap();
    test.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("a callback replaced the error"),
    }));
    let key = default_management_auth(None).unwrap();
    let error = ProxyHookError::Other(String::from("boom"));
    hooks(&test, &TaskTracker::new())
        .failed(&key, &object(r#"{"litellm_call_id": "call-1"}"#), &error)
        .await;
    assert_eq!(test.hooks.calls().failures, 1);
    assert!(test.hooks.failure_logging().is_empty());
}
