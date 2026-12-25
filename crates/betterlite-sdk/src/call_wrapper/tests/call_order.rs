use std::sync::Arc;

use betterlite_models::decisions::Json;

use super::support::MarkingHook;
use super::support::Stub;
use super::support::cache_hit;
use super::support::chat_request;
use super::support::chat_stream;
use super::support::fixture;
use super::support::response;
use super::support::run_sync;
use super::support::started_logging;
use super::support::value;
use crate::call_setup::correlation::CallOutcome;
use crate::call_setup::hooks::DeploymentHook;
use crate::call_wrapper::state::WrapperOptions;

#[test]
fn sync_call_returns_the_stub_result_with_one_call_and_a_call_id() {
    let mut fixture = fixture();
    let body = value(r#"{"id":"chat-1"}"#);
    let stub = Stub::responding("completion", response(body.clone()));
    let outcome = run_sync(&mut fixture, &stub, chat_request("{}")).expect("the call succeeds");
    assert_eq!(outcome, response(body));
    assert_eq!(stub.call_count(), 1);
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(
        seen.get("litellm_call_id"),
        Some(&Json::Text(String::from("generated-1")))
    );
}

#[tokio::test]
async fn async_call_returns_the_stub_result_with_one_call_and_a_call_id() {
    let mut fixture = fixture();
    let body = value(r#"{"id":"chat-1"}"#);
    let stub = Stub::responding("acompletion", response(body.clone()));
    let outcome = fixture
        .wrapper
        .call(&stub, chat_request("{}"), WrapperOptions::default())
        .await
        .expect("the call succeeds");
    assert_eq!(outcome, response(body));
    assert_eq!(stub.call_count(), 1);
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(
        seen.get("litellm_call_id"),
        Some(&Json::Text(String::from("generated-1")))
    );
}

#[test]
fn sync_call_keeps_the_callers_call_id() {
    let mut fixture = fixture();
    let stub = Stub::new("completion");
    run_sync(
        &mut fixture,
        &stub,
        chat_request(r#"{"litellm_call_id":"call-7"}"#),
    )
    .expect("the call succeeds");
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(
        seen.get("litellm_call_id"),
        Some(&Json::Text(String::from("call-7")))
    );
}

#[test]
fn sync_call_modifies_max_tokens_before_the_stub() {
    let mut fixture = fixture();
    let stub = Stub::new("completion");
    run_sync(&mut fixture, &stub, chat_request(r#"{"max_tokens":10}"#)).expect("the call succeeds");
    assert_eq!(
        fixture.tokens.calls(),
        vec![(String::from("gpt-4o"), None, 10_i64)]
    );
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(seen.get("max_tokens"), Some(&value("9")));
}

#[test]
fn sync_call_runs_post_call_and_the_success_log() {
    let mut fixture = fixture().with_cache();
    let body = value(r#"{"id":"chat-1"}"#);
    let stub = Stub::responding("completion", response(body.clone()));
    run_sync(&mut fixture, &stub, chat_request("{}")).expect("the call succeeds");
    assert_eq!(fixture.cache.stored(), vec![response(body)]);
    assert_eq!(fixture.metadata.count(), 1);
    assert_eq!(fixture.logging.events(), vec![String::from("success:chat")]);
    assert_eq!(fixture.scheduler.count(), 0);
}

#[test]
fn sync_call_runs_no_deployment_hooks() {
    let hook: Arc<dyn DeploymentHook> = Arc::new(MarkingHook::new("marker", "hooked"));
    let mut fixture = fixture().with_hooks(vec![hook]);
    let stub = Stub::new("completion");
    run_sync(&mut fixture, &stub, chat_request("{}")).expect("the call succeeds");
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(seen.get("hooked"), None);
}

#[tokio::test]
async fn async_call_runs_the_pre_call_hook_before_the_stub() {
    let hook: Arc<dyn DeploymentHook> = Arc::new(MarkingHook::new("marker", "hooked"));
    let mut fixture = fixture().with_hooks(vec![hook]);
    let stub = Stub::new("acompletion");
    fixture
        .wrapper
        .call(&stub, chat_request("{}"), WrapperOptions::default())
        .await
        .expect("the call succeeds");
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(seen.get("hooked"), Some(&Json::Bool(true)));
}

#[tokio::test]
async fn async_call_marks_the_response_through_the_success_hook() {
    let hook: Arc<dyn DeploymentHook> = Arc::new(MarkingHook::new("marker", "hooked"));
    let mut fixture = fixture().with_hooks(vec![hook]);
    let stub = Stub::responding("acompletion", response(value(r#"{"id":"chat-1"}"#)));
    let outcome = fixture
        .wrapper
        .call(&stub, chat_request("{}"), WrapperOptions::default())
        .await
        .expect("the call succeeds");
    assert_eq!(outcome, response(value(r#"{"id":"chat-1","hooked":true}"#)));
}

#[tokio::test]
async fn async_call_logs_success_in_the_background() {
    let mut fixture = fixture();
    let stub = Stub::new("acompletion");
    fixture
        .wrapper
        .call(&stub, chat_request("{}"), WrapperOptions::default())
        .await
        .expect("the call succeeds");
    assert_eq!(
        fixture.logging.events(),
        vec![String::from("sync_callbacks:chat")]
    );
    assert_eq!(fixture.scheduler.count(), 1);
    let mut jobs = fixture.scheduler.take();
    let job = jobs.remove(0);
    job.deliver().await;
    assert_eq!(
        fixture.logging.events(),
        vec![
            String::from("sync_callbacks:chat"),
            String::from("async_success:chat")
        ]
    );
}

#[test]
fn sync_async_flagged_request_takes_the_short_path() {
    let mut fixture = fixture();
    let body = value(r#"{"id":"chat-1"}"#);
    let stub = Stub::responding("completion", response(body.clone()));
    let outcome = run_sync(&mut fixture, &stub, chat_request(r#"{"acompletion":true}"#))
        .expect("the short path answers");
    assert_eq!(outcome, response(body));
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(seen.get("litellm_call_id"), None);
    assert!(stub.last_handle().is_none());
    assert!(fixture.logging.events().is_empty());
}

#[test]
fn sync_async_flagged_complete_stream_is_assembled() {
    let mut fixture = fixture();
    let stub = Stub::responding(
        "completion",
        chat_stream(value(r#"{"assembled":true}"#), false),
    );
    let request = chat_request(r#"{"acompletion":true,"stream":true,"complete_response":true}"#);
    let outcome = run_sync(&mut fixture, &stub, request).expect("the short path answers");
    assert_eq!(outcome, response(value(r#"{"assembled":true}"#)));
    assert_eq!(stub.call_count(), 1);
}

#[test]
fn sync_aspeech_flagged_request_returns_before_the_post_call_steps() {
    let mut fixture = fixture().with_cache();
    let stub = Stub::responding("completion", response(value(r#"{"id":"chat-1"}"#)));
    let outcome = run_sync(&mut fixture, &stub, chat_request(r#"{"aspeech":true}"#))
        .expect("the call succeeds");
    assert_eq!(outcome, response(value(r#"{"id":"chat-1"}"#)));
    assert!(fixture.cache.stored().is_empty());
    assert_eq!(fixture.metadata.count(), 0);
    assert!(fixture.logging.events().is_empty());
}

#[tokio::test]
async fn async_call_drops_the_internal_call_flag() {
    let mut fixture = fixture();
    let stub = Stub::new("acompletion");
    let request = chat_request(r#"{"_is_litellm_internal_call":true}"#);
    fixture
        .wrapper
        .call(&stub, request, WrapperOptions::default())
        .await
        .expect("the call succeeds");
    let calls = stub.calls();
    let seen = calls.first().expect("the stub saw one request");
    assert_eq!(seen.get("_is_litellm_internal_call"), None);
}

#[tokio::test]
async fn async_response_call_restores_the_correlation_context() {
    let mut fixture = fixture();
    let handle = started_logging(&mut fixture);
    let restored = handle
        .state
        .lock()
        .expect("the state lock is free")
        .correlation
        .pre_call
        .trace_id
        .clone();
    handle
        .correlation
        .lock()
        .expect("the correlation lock is free")
        .trace_id = String::from("active-trace");
    let stub = Stub::new("acompletion");
    fixture
        .wrapper
        .call(
            &stub,
            chat_request("{}"),
            WrapperOptions {
                logging: Some(handle.clone()),
                internal_call: false,
            },
        )
        .await
        .expect("the call succeeds");
    let trace_id = handle
        .correlation
        .lock()
        .expect("the correlation lock is free")
        .trace_id
        .clone();
    assert_eq!(trace_id, restored);
    assert_eq!(restored, "");
}

#[tokio::test]
async fn async_chat_stream_keeps_the_correlation_context() {
    let mut fixture = fixture();
    let handle = started_logging(&mut fixture);
    handle
        .correlation
        .lock()
        .expect("the correlation lock is free")
        .trace_id = String::from("active-trace");
    let stream = chat_stream(value(r#"{"id":"stream-1"}"#), false);
    let stub = Stub::responding("acompletion", stream.clone());
    let outcome = fixture
        .wrapper
        .call(
            &stub,
            chat_request(r#"{"stream":true}"#),
            WrapperOptions {
                logging: Some(handle.clone()),
                internal_call: false,
            },
        )
        .await
        .expect("the stream returns");
    assert_eq!(outcome, stream);
    let trace_id = handle
        .correlation
        .lock()
        .expect("the correlation lock is free")
        .trace_id
        .clone();
    assert_eq!(trace_id, "active-trace");
}

#[tokio::test]
async fn async_call_syncs_the_logging_stream_flag() {
    let mut fixture = fixture().with_cache();
    let handle = started_logging(&mut fixture);
    handle.state.lock().expect("the state lock is free").stream = Some(false);
    fixture
        .cache
        .set_found(cache_hit(response(value(r#"{"cached":true}"#))));
    let stub = Stub::new("acompletion");
    fixture
        .wrapper
        .call(
            &stub,
            chat_request(r#"{"stream":true}"#),
            WrapperOptions {
                logging: Some(handle.clone()),
                internal_call: false,
            },
        )
        .await
        .expect("the cache answers");
    assert_eq!(stub.call_count(), 0);
    let stream = handle.state.lock().expect("the state lock is free").stream;
    assert_eq!(stream, Some(true));
}

#[test]
fn sync_async_flagged_stream_without_complete_response_is_not_assembled() {
    let mut fixture = fixture();
    let stream = chat_stream(value(r#"{"id":"stream-1"}"#), false);
    let stub = Stub::responding("completion", stream.clone());
    let request = chat_request(r#"{"acompletion":true,"stream":true}"#);
    let outcome = run_sync(&mut fixture, &stub, request).expect("the short path answers");
    assert_eq!(outcome, stream);
}

#[test]
fn sync_call_hands_the_answers_hidden_params_to_the_metadata_step() {
    let mut fixture = fixture();
    let body =
        value(r#"{"id":"chat-1","_hidden_params":{"model_id":"m-1"},"object":"chat.completion"}"#);
    let stub = Stub::responding("completion", response(body));
    let outcome = run_sync(&mut fixture, &stub, chat_request("{}")).expect("the call succeeds");
    let CallOutcome::Response(Json::Object(fields)) = &outcome else {
        panic!("the call answers a response body");
    };
    let keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    assert_eq!(keys, ["id", "_hidden_params", "object"]);
    let stamped = value(
        r#"{"id":"chat-1","_hidden_params":{"model_id":"m-1","stamped":true},"object":"chat.completion"}"#,
    );
    assert_eq!(outcome, response(stamped));
    let answer = value(r#"{"id":"chat-1","object":"chat.completion"}"#);
    assert_eq!(
        fixture.metadata.updates(),
        vec![(String::from("completion"), true, Some(answer))]
    );
}

#[tokio::test]
async fn async_call_with_null_hidden_params_hands_the_step_an_empty_map() {
    let mut fixture = fixture();
    let body = value(r#"{"id":"chat-1","_hidden_params":null}"#);
    let stub = Stub::responding("acompletion", response(body));
    let outcome = fixture
        .wrapper
        .call(&stub, chat_request("{}"), WrapperOptions::default())
        .await
        .expect("the call succeeds");
    let stamped = value(r#"{"id":"chat-1","_hidden_params":{"stamped":true}}"#);
    assert_eq!(outcome, response(stamped));
    assert_eq!(
        fixture.metadata.updates(),
        vec![(
            String::from("acompletion"),
            true,
            Some(value(r#"{"id":"chat-1"}"#))
        )]
    );
}

#[tokio::test]
async fn async_call_without_hidden_params_hands_the_step_none() {
    let mut fixture = fixture();
    let body = value(r#"{"id":"msg-1","type":"message"}"#);
    let stub = Stub::responding("acompletion", response(body.clone()));
    let outcome = fixture
        .wrapper
        .call(&stub, chat_request("{}"), WrapperOptions::default())
        .await
        .expect("the call succeeds");
    assert_eq!(outcome, response(body));
    assert_eq!(
        fixture.metadata.updates(),
        vec![(String::from("acompletion"), false, None)]
    );
}
