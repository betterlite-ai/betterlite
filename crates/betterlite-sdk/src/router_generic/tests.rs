#![cfg(test)]

mod caller_selection;
mod compaction;
mod logging_handle;
pub(crate) mod support;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_core::api::messages_native_call::records::{
    CallSettings, IS_ASYNC_KEY, MessagesNativeCallInput,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::api::passthrough_call::PassthroughBody;
use betterlite_error::envelope::WireField;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use futures_util::task::noop_waker;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::pin::pin;

use self::support::{
    DEPLOYMENT_MODEL, ExecutorAnswer, FakeExecutor, FakeStream, GROUP, Harness, LiveFacts,
    MessagesAnswer, VIDEO, counts, deployment, harness, json, lock, object, request, text,
    video_call,
};
use super::messages_stream::MessagesStream;
use super::ports::MessagesAttempt;
use super::session::resolved_session_model;
use super::{
    ANTHROPIC_MESSAGES, BLOCKING_FUNCTION, CACHING, CUSTOM_LLM_PROVIDER, ENDPOINT,
    GENERIC_FUNCTION, MESSAGES_ATTEMPT, MID_STREAM_CONTROLS_KEY, MODEL, ORIGINAL_GENERIC_FUNCTION,
    PLAIN_ATTEMPT, RouterGeneric, SESSION, SPECIFIC_DEPLOYMENT,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream as _,
};
use crate::router_completion::ORIGINAL_FUNCTION;
use crate::router_completion::types::RouterError;

fn body(outcome: GenericOutcome) -> Json {
    match outcome {
        GenericOutcome::Json(body) => body,
        GenericOutcome::Bytes(_) | GenericOutcome::Stream(_) | GenericOutcome::Http(_) => {
            panic!("the executor answers JSON")
        }
    }
}

fn call_error(result: Result<GenericOutcome, GenericError>) -> GenericError {
    match result {
        Ok(_) => panic!("the call should have failed"),
        Err(error) => error,
    }
}

fn failed(error: GenericError) -> GenericFailure {
    match error {
        GenericError::Failed(failure) => *failure,
        GenericError::UnknownCallType(call_type) => {
            panic!("the call failed on the unknown type {call_type}")
        }
    }
}

fn cause_message(error: GenericError) -> String {
    let failure = failed(error);
    failure.cause.to_string()
}

fn executor(test_harness: &Harness) -> Arc<FakeExecutor> {
    Arc::clone(&test_harness.fakes.executor)
}

fn executor_args(test_harness: &Harness) -> RequestMap {
    let calls = lock(&test_harness.fakes.executor.calls);
    calls[0].args.clone()
}

fn run_request(test_harness: &Harness) -> RequestMap {
    let runs = lock(&test_harness.fakes.fallbacks.runs);
    runs[0].run.request.clone()
}

fn video_request() -> RequestMap {
    request(&[("model", text(GROUP)), ("prompt", text("a cat"))])
}

fn anthropic_request() -> RequestMap {
    request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", json("32")),
    ])
}

fn refusal_body() -> Json {
    json(
        r#"{"id":"msg_1","type":"message","stop_reason":"refusal","stop_details":{"type":"refusal","category":"hate"}}"#,
    )
}

#[tokio::test]
async fn dispatch_anthropic_messages_reaches_the_b312_entry() {
    let test_harness = harness();
    let outcome = test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(ANTHROPIC_MESSAGES),
            args: anthropic_request(),
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    assert_eq!(lock(&test_harness.fakes.entry.calls).len(), 1);
    assert_eq!(
        lock(&test_harness.fakes.entry.calls)[0].0,
        ANTHROPIC_MESSAGES
    );
    assert_eq!(lock(&test_harness.fakes.messages.inputs).len(), 1);
    let run = run_request(&test_harness);
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(MESSAGES_ATTEMPT)));
    assert_eq!(
        run.get(MID_STREAM_CONTROLS_KEY).cloned(),
        Some(Json::Object(object(&[("num_retries", json("2"))])))
    );
}

#[tokio::test]
async fn dispatch_other_call_types_take_the_plain_generic_call() {
    let test_harness = harness();
    let outcome = test_harness
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args: video_request(),
            logging: None,
            caller: None,
        })
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let run = run_request(&test_harness);
    assert_eq!(run.get(MODEL), Some(&text(GROUP)));
    assert_eq!(run.get(ORIGINAL_GENERIC_FUNCTION), Some(&text(VIDEO)));
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(PLAIN_ATTEMPT)));
    assert_eq!(run.get(MID_STREAM_CONTROLS_KEY), None);
    assert!(lock(&test_harness.fakes.entry.calls).is_empty());
    assert!(lock(&test_harness.fakes.controls.calls).is_empty());
}

#[tokio::test]
async fn dispatch_an_unknown_call_type_is_unknown() {
    let test_harness = harness();
    let error = call_error(
        test_harness
            .router
            .generic_call(GenericRequest {
                call_type: String::from("realtime"),
                args: video_request(),
                logging: None,
                caller: None,
            })
            .await,
    );
    match error {
        GenericError::UnknownCallType(call_type) => assert_eq!(call_type, "realtime"),
        GenericError::Failed(_) => panic!("an unknown type is not a provider failure"),
    }
    assert!(lock(&test_harness.fakes.fallbacks.runs).is_empty());
}

#[tokio::test]
async fn dispatch_a_duplicate_call_type_is_rejected() {
    let test_harness = harness();
    let duplicate_source = Arc::clone(&test_harness.fakes.executor);
    let duplicate: Arc<dyn GenericCallExecutor> = duplicate_source;
    let error = RouterGeneric::new(
        test_harness.parts,
        vec![(String::from(ANTHROPIC_MESSAGES), duplicate)],
    )
    .err()
    .unwrap();
    assert_eq!(error.0, ANTHROPIC_MESSAGES);
}

#[tokio::test]
async fn generic_fallbacks_sets_the_chain_keys_and_metadata() {
    let test_harness = harness();
    let outcome = test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let run = run_request(&test_harness);
    assert_eq!(run.get(MODEL), Some(&text(GROUP)));
    assert_eq!(run.get(ORIGINAL_GENERIC_FUNCTION), Some(&text(VIDEO)));
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(PLAIN_ATTEMPT)));
    let updates = lock(&test_harness.fakes.fallbacks.updates);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].model, GROUP);
    assert_eq!(updates[0].metadata_key, "litellm_metadata");
}

#[tokio::test]
async fn generic_fallbacks_with_an_attempt_stores_the_controls() {
    let test_harness = harness();
    let attempt_source = Arc::clone(&test_harness.fakes.attempt);
    let attempt: Arc<dyn MessagesAttempt> = attempt_source;
    let outcome = test_harness
        .router
        .generic_call_with_fallbacks(
            executor(&test_harness),
            Some(attempt),
            video_call(video_request()),
        )
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let run = run_request(&test_harness);
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(MESSAGES_ATTEMPT)));
    assert_eq!(
        run.get(MID_STREAM_CONTROLS_KEY).cloned(),
        Some(Json::Object(object(&[("num_retries", json("2"))])))
    );
    let calls = lock(&test_harness.fakes.controls.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].get(ORIGINAL_FUNCTION),
        Some(&text(MESSAGES_ATTEMPT))
    );
    assert_eq!(lock(&test_harness.fakes.attempt.requests).len(), 1);
}

#[tokio::test]
async fn generic_fallbacks_returns_the_walk_error_unchanged() {
    let test_harness = harness();
    *lock(&test_harness.fakes.fallbacks.run_error) =
        Some(GenericError::from(plain_error("the chain is down")));
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
            .await,
    );
    assert!(cause_message(error).contains("the chain is down"));
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_builds_the_arguments_in_litellm_order() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), text("/model/my-group/invoke"));
    request.insert(
        String::from(SESSION),
        json(r#"{"model":"my-group","voice":"alloy"}"#),
    );
    let outcome = test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let args = executor_args(&test_harness);
    assert_eq!(args.get(MODEL), Some(&text(DEPLOYMENT_MODEL)));
    assert_eq!(args.get(CACHING), Some(&Json::Bool(true)));
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), Some(&text("openai")));
    assert_eq!(args.get(ENDPOINT), Some(&text("/v2/rewritten")));
    assert_eq!(args.get("compacted"), Some(&Json::Bool(true)));
    let expected_session = json(r#"{"model":"dep-deepseek","voice":"alloy"}"#);
    assert_eq!(args.get(SESSION), Some(&expected_session));
    let expected_info = Json::Object(deployment().model_info);
    assert_eq!(args.get("model_info"), Some(&expected_info));
    assert_generic_argument_order(&test_harness, &args);
}

fn assert_generic_argument_order(test_harness: &Harness, args: &RequestMap) {
    let model_at = args.get_index_of(MODEL).expect("the model is set");
    let caching_at = args.get_index_of(CACHING).expect("caching is set");
    let session_at = args.get_index_of(SESSION).expect("the session is set");
    let provider_at = args
        .get_index_of(CUSTOM_LLM_PROVIDER)
        .expect("the provider is set");
    let compacted_at = args.get_index_of("compacted").expect("compaction ran");
    assert!(model_at < caching_at, "the deployment data comes first");
    assert!(
        caching_at < session_at,
        "the request merges before the session"
    );
    assert!(
        session_at < provider_at,
        "the provider is set after the session"
    );
    assert!(provider_at < compacted_at, "compaction runs last");
    let rewrites = lock(&test_harness.fakes.endpoints.rewrites);
    assert_eq!(rewrites.len(), 1);
    assert_eq!(rewrites[0].0, "/model/my-group/invoke");
    assert_eq!(rewrites[0].1, GROUP);
    assert_eq!(rewrites[0].2, DEPLOYMENT_MODEL);
    let updates = lock(&test_harness.fakes.deployments.updates);
    assert_eq!(updates[0].1, GENERIC_FUNCTION);
}

#[tokio::test]
async fn generic_attempt_drops_the_helper_function_key_from_the_arguments() {
    let test_harness = harness();
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
        .await
        .unwrap();
    let args = executor_args(&test_harness);
    assert_eq!(args.get(ORIGINAL_GENERIC_FUNCTION), None);
    assert_eq!(args.get(ORIGINAL_FUNCTION), Some(&text(PLAIN_ATTEMPT)));
}

#[tokio::test]
async fn generic_attempt_omits_the_provider_when_none_is_known() {
    let test_harness = harness();
    *lock(&test_harness.fakes.providers.provider) = None;
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
        .await
        .unwrap();
    let args = executor_args(&test_harness);
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), None);
}

#[tokio::test]
async fn generic_attempt_counts_total_and_success_by_deployment() {
    let test_harness = harness();
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
        .await
        .unwrap();
    let used = counts(&test_harness.completion, DEPLOYMENT_MODEL);
    assert_eq!(used.total, 1);
    assert_eq!(used.success, 1);
    assert_eq!(used.fail, 0);
    assert_eq!(counts(&test_harness.completion, GROUP).total, 0);
    assert_eq!(lock(&test_harness.fakes.routing.selections).len(), 1);
    assert_eq!(
        *lock(&test_harness.fakes.routing.checks),
        vec![String::from(GROUP)]
    );
}

#[tokio::test]
async fn generic_attempt_keeps_an_http_outcome() {
    let test_harness = harness();
    *lock(&test_harness.fakes.executor.answer) = ExecutorAnswer::Http(204);
    let outcome = test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
        .await
        .unwrap();
    let GenericOutcome::Http(reply) = outcome else {
        panic!("the executor answered http");
    };
    assert_eq!(reply.status, 204);
    let PassthroughBody::Full(body) = reply.body else {
        panic!("the fake answers a full body");
    };
    assert_eq!(&body[..], b"relay");
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        1
    );
}

#[tokio::test]
async fn generic_attempt_stamps_and_counts_an_executor_error() {
    let test_harness = harness();
    *lock(&test_harness.fakes.executor.answer) =
        ExecutorAnswer::Error(plain_error("upstream broke"));
    let failure = failed(call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
            .await,
    ));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    assert!(cause_message(GenericError::Failed(Box::new(failure))).contains("upstream broke"));
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        0
    );
    assert_eq!(lock(&test_harness.fakes.stamps.stamped).len(), 1);
    assert_eq!(lock(&test_harness.fakes.stamps.stamped)[0], GROUP);
}

#[tokio::test]
async fn generic_attempt_returns_a_selection_error_without_a_stamp() {
    let test_harness = harness();
    *lock(&test_harness.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
            .await,
    );
    assert!(failed(error).failed_deployment_id.is_none());
    assert!(lock(&test_harness.fakes.stamps.stamped).is_empty());
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_attempt_rejects_a_failed_pre_call_check() {
    let test_harness = harness();
    test_harness
        .fakes
        .clients
        .give_slot
        .store(true, Ordering::SeqCst);
    *lock(&test_harness.fakes.routing.check_error) =
        Some(RouterError::from("the deployment is over its rpm limit"));
    let failure = failed(call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
            .await,
    ));
    assert!(failure.cause.to_string().contains("rpm limit"));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
    assert_eq!(lock(&test_harness.fakes.clients.slot_requests).len(), 1);
    assert!(test_harness.fakes.clients.released.load(Ordering::SeqCst));
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert_eq!(counts(&test_harness.completion, DEPLOYMENT_MODEL).total, 1);
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        0
    );
    assert_eq!(lock(&test_harness.fakes.stamps.stamped).len(), 1);
}

#[tokio::test]
async fn generic_attempt_counts_and_stamps_a_compaction_failure() {
    let test_harness = harness();
    *lock(&test_harness.fakes.compaction.fail_with) = Some(RouterError::from("too long"));
    let failure = failed(call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
            .await,
    ));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert_eq!(counts(&test_harness.completion, DEPLOYMENT_MODEL).total, 1);
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        0
    );
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_passes_the_call_type_to_compaction() {
    let test_harness = harness();
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
        .await
        .unwrap();
    let calls = lock(&test_harness.fakes.compaction.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, VIDEO);
}

#[tokio::test]
async fn generic_attempt_rejects_a_non_text_model_as_an_argument() {
    let test_harness = harness();
    let request = request(&[("model", json("7")), ("prompt", text("a cat"))]);
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
            .await,
    );
    assert_eq!(cause_message(error), "the model argument is not a string");
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 0);
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_rejects_a_non_text_endpoint() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), json("7"));
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the endpoint argument is not a string"
    );
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
}

#[rstest]
#[case::empty(text(""))]
#[case::null(Json::Null)]
#[tokio::test]
async fn generic_attempt_leaves_an_empty_or_null_endpoint_alone(#[case] endpoint: Json) {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), endpoint.clone());
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
        .await
        .unwrap();
    let args = executor_args(&test_harness);
    assert_eq!(args.get(ENDPOINT), Some(&endpoint));
    assert!(lock(&test_harness.fakes.endpoints.rewrites).is_empty());
}

#[rstest]
#[case::given_true(Some(Json::Bool(true)), Some(GROUP))]
#[case::given_false(Some(Json::Bool(false)), None)]
#[case::absent(None, None)]
#[case::null(Some(Json::Null), None)]
#[tokio::test]
async fn generic_attempt_reads_the_specific_deployment_flag(
    #[case] given: Option<Json>,
    #[case] expected: Option<&str>,
) {
    let test_harness = harness();
    let mut request = video_request();
    if let Some(value) = given {
        request.insert(String::from(SPECIFIC_DEPLOYMENT), value);
    }
    test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
        .await
        .unwrap();
    let specifics = lock(&test_harness.fakes.routing.specifics);
    assert_eq!(specifics[0].as_deref(), expected);
}

#[tokio::test]
async fn generic_attempt_rejects_a_non_boolean_specific_deployment() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(SPECIFIC_DEPLOYMENT), text("dep-1"));
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the specific_deployment argument is not a boolean"
    );
    assert!(lock(&test_harness.fakes.routing.selections).is_empty());
}

#[tokio::test]
async fn generic_passthrough_calls_the_executor_after_a_failed_selection() {
    let test_harness = harness();
    *lock(&test_harness.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let mut request = video_request();
    request.insert(
        String::from("passthrough_on_no_deployment"),
        Json::Bool(true),
    );
    request.insert(String::from(SPECIFIC_DEPLOYMENT), Json::Bool(true));
    request.insert(String::from(ENDPOINT), text("/model/my-group/invoke"));
    let outcome = test_harness
        .router
        .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let args = executor_args(&test_harness);
    assert_eq!(args.get("passthrough_on_no_deployment"), None);
    assert_eq!(args.get("specific_deployment"), None);
    assert_eq!(args.get(MODEL), Some(&text(GROUP)));
    assert_eq!(args.get(ENDPOINT), Some(&text("/model/my-group/invoke")));
    assert!(lock(&test_harness.fakes.stamps.stamped).is_empty());
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 0);
}

#[tokio::test]
async fn generic_passthrough_counts_an_executor_error_without_a_stamp() {
    let test_harness = harness();
    *lock(&test_harness.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    *lock(&test_harness.fakes.executor.answer) =
        ExecutorAnswer::Error(plain_error("upstream broke"));
    let mut request = video_request();
    request.insert(
        String::from("passthrough_on_no_deployment"),
        Json::Bool(true),
    );
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
            .await,
    );
    assert!(failed(error).failed_deployment_id.is_none());
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert!(lock(&test_harness.fakes.stamps.stamped).is_empty());
}

#[tokio::test]
async fn generic_passthrough_without_the_flag_returns_the_selection_error() {
    let test_harness = harness();
    *lock(&test_harness.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(video_request()))
            .await,
    );
    assert!(cause_message(error).contains("no deployment"));
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_passthrough_rejects_a_non_boolean_flag() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from("passthrough_on_no_deployment"), text("yes"));
    let error = call_error(
        test_harness
            .router
            .generic_call_with_fallbacks(executor(&test_harness), None, video_call(request))
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the passthrough_on_no_deployment argument is not a boolean"
    );
    assert!(lock(&test_harness.fakes.routing.selections).is_empty());
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_refusal_raises_the_safeguard_error() {
    let test_harness = harness();
    test_harness
        .fakes
        .clients
        .give_slot
        .store(true, Ordering::SeqCst);
    *lock(&test_harness.fakes.refusal.raises) = true;
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Response(refusal_body());
    let failure = failed(call_error(
        test_harness
            .router
            .anthropic_messages(anthropic_request())
            .await,
    ));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    assert_refusal_class(failure.cause);
    let calls = lock(&test_harness.fakes.refusal.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, ANTHROPIC_MESSAGES);
    assert_eq!(calls[0].1, GROUP);
    assert!(test_harness.fakes.clients.released.load(Ordering::SeqCst));
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        0
    );
    assert_eq!(counts(&test_harness.completion, DEPLOYMENT_MODEL).total, 1);
}

fn assert_refusal_class(cause: FailureCause) {
    match cause {
        FailureCause::Class(ErrorClass::ContentPolicyViolation(details)) => {
            assert_eq!(
                details.message,
                "Anthropic safeguard refusal (category: hate)."
            );
            assert_eq!(details.model.as_deref(), Some(GROUP));
            assert_eq!(details.provider.as_deref(), Some("anthropic"));
        }
        FailureCause::Class(_)
        | FailureCause::Passthrough(_)
        | FailureCause::Argument { .. }
        | FailureCause::Messages { .. }
        | FailureCause::Hop { .. }
        | FailureCause::Context { .. } => {
            panic!("a refused answer raises the content policy error")
        }
    }
}

#[tokio::test]
async fn generic_refusal_without_a_fallback_is_a_success() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Response(refusal_body());
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), refusal_body());
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        1
    );
    assert_eq!(lock(&test_harness.fakes.refusal.calls).len(), 1);
}

#[tokio::test]
async fn generic_refusal_requires_the_stop_details_shape() {
    let test_harness = harness();
    *lock(&test_harness.fakes.refusal.raises) = true;
    *lock(&test_harness.fakes.messages.answer) =
        MessagesAnswer::Response(json(r#"{"stop_reason":"refusal","stop_details":"none"}"#));
    test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        1
    );
}

#[tokio::test]
async fn generic_refusal_skips_a_non_json_outcome() {
    let test_harness = harness();
    *lock(&test_harness.fakes.refusal.raises) = true;
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec()]);
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(_) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        1
    );
    assert!(lock(&test_harness.fakes.refusal.calls).is_empty());
}

#[test]
fn session_rewrites_an_object_that_names_a_model() {
    let session = json(r#"{"voice":"alloy","model":"my-group"}"#);
    let resolved = resolved_session_model(Some(&session), DEPLOYMENT_MODEL);
    assert_eq!(
        resolved,
        JsonObject::from([(
            String::from(SESSION),
            json(r#"{"voice":"alloy","model":"dep-deepseek"}"#)
        )])
    );
    let Some(Json::Object(fields)) = resolved.get(SESSION) else {
        panic!("the session map is rewritten");
    };
    let names: Vec<&str> = fields.keys().map(String::as_str).collect();
    assert_eq!(names, vec!["voice", "model"]);
}

#[test]
fn session_ignores_an_object_without_a_model() {
    let session = json(r#"{"voice":"alloy"}"#);
    assert_eq!(
        resolved_session_model(Some(&session), DEPLOYMENT_MODEL),
        JsonObject::new()
    );
}

#[rstest]
#[case::absent(None)]
#[case::null(Some(json("null")))]
#[case::text(Some(json(r#""alloy""#)))]
#[case::list(Some(json(r#"["alloy"]"#)))]
fn session_ignores_values_that_are_not_objects(#[case] session: Option<Json>) {
    assert_eq!(
        resolved_session_model(session.as_ref(), DEPLOYMENT_MODEL),
        JsonObject::new()
    );
}

#[test]
fn session_reads_a_null_model_as_present() {
    let session = json(r#"{"model":null}"#);
    let resolved = resolved_session_model(Some(&session), DEPLOYMENT_MODEL);
    let Some(Json::Object(fields)) = resolved.get(SESSION) else {
        panic!("the session map is rewritten");
    };
    assert_eq!(fields.get(MODEL), Some(&text(DEPLOYMENT_MODEL)));
}

#[tokio::test]
async fn blocking_follows_the_single_pass_order() {
    let test_harness = harness();
    test_harness
        .fakes
        .clients
        .give_slot
        .store(true, Ordering::SeqCst);
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), text("/model/my-group/invoke"));
    request.insert(String::from(SPECIFIC_DEPLOYMENT), Json::Bool(true));
    let outcome = test_harness
        .router
        .generic_call_blocking(VIDEO, executor(&test_harness), request)
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let args = executor_args(&test_harness);
    assert_eq!(args.get(MODEL), Some(&text(DEPLOYMENT_MODEL)));
    assert_eq!(
        args.get(ENDPOINT),
        Some(&text("/model/dep-deepseek/invoke"))
    );
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), Some(&text("openai")));
    assert_eq!(args.get(CACHING), Some(&Json::Bool(true)));
    assert_eq!(args.get("specific_deployment"), None);
    assert!(args.get("compacted").is_none());
    assert_blocking_side_effects(&test_harness, &args);
}

fn assert_blocking_side_effects(test_harness: &Harness, args: &RequestMap) {
    let provider_at = args
        .get_index_of(CUSTOM_LLM_PROVIDER)
        .expect("the provider is set");
    let caching_at = args.get_index_of(CACHING).expect("caching is set");
    let endpoint_at = args.get_index_of(ENDPOINT).expect("the endpoint is set");
    assert!(
        provider_at < caching_at,
        "the provider is bound before caching"
    );
    assert!(caching_at < endpoint_at, "the request merges after caching");
    let updates = lock(&test_harness.fakes.fallbacks.updates);
    assert_eq!(updates[0].model, GROUP);
    assert_eq!(updates[0].metadata_key, "litellm_metadata");
    let deployments = lock(&test_harness.fakes.deployments.updates);
    assert_eq!(deployments.len(), 1);
    assert_eq!(deployments[0].1, BLOCKING_FUNCTION);
    let used = counts(&test_harness.completion, DEPLOYMENT_MODEL);
    assert_eq!(used.total, 1);
    assert_eq!(used.success, 1);
    assert!(lock(&test_harness.fakes.compaction.calls).is_empty());
    assert!(lock(&test_harness.fakes.clients.slot_requests).is_empty());
    assert!(lock(&test_harness.fakes.routing.selections).is_empty());
    assert_eq!(lock(&test_harness.fakes.routing.sync_selections).len(), 1);
    assert_eq!(lock(&test_harness.fakes.routing.sync_checks).len(), 1);
}

#[tokio::test]
async fn blocking_sends_a_null_provider_when_none_is_known() {
    let test_harness = harness();
    *lock(&test_harness.fakes.providers.provider) = None;
    test_harness
        .router
        .generic_call_blocking(VIDEO, executor(&test_harness), video_request())
        .await
        .unwrap();
    let args = executor_args(&test_harness);
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), Some(&Json::Null));
}

#[tokio::test]
async fn blocking_counts_the_group_and_stamps_nothing() {
    let test_harness = harness();
    *lock(&test_harness.fakes.executor.answer) =
        ExecutorAnswer::Error(plain_error("upstream broke"));
    let error = call_error(
        test_harness
            .router
            .generic_call_blocking(VIDEO, executor(&test_harness), video_request())
            .await,
    );
    assert!(failed(error).failed_deployment_id.is_none());
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert_eq!(
        counts(&test_harness.completion, DEPLOYMENT_MODEL).success,
        0
    );
    assert!(lock(&test_harness.fakes.stamps.stamped).is_empty());
}

#[tokio::test]
async fn blocking_counts_a_selection_failure() {
    let test_harness = harness();
    *lock(&test_harness.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let error = call_error(
        test_harness
            .router
            .generic_call_blocking(VIDEO, executor(&test_harness), video_request())
            .await,
    );
    assert!(cause_message(error).contains("no deployment"));
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert!(lock(&test_harness.fakes.executor.calls).is_empty());
}

#[rstest]
#[case::given_true(Some(Json::Bool(true)), Some(GROUP))]
#[case::given_false(Some(Json::Bool(false)), None)]
#[case::absent(None, None)]
#[case::null(Some(Json::Null), None)]
#[tokio::test]
async fn blocking_reads_the_specific_deployment_flag(
    #[case] given: Option<Json>,
    #[case] expected: Option<&str>,
) {
    let test_harness = harness();
    let mut request = video_request();
    if let Some(value) = given {
        request.insert(String::from(SPECIFIC_DEPLOYMENT), value);
    }
    test_harness
        .router
        .generic_call_blocking(VIDEO, executor(&test_harness), request)
        .await
        .unwrap();
    let specifics = lock(&test_harness.fakes.routing.specifics);
    assert_eq!(specifics[0].as_deref(), expected);
}

#[tokio::test]
async fn blocking_rejects_a_non_boolean_specific_deployment() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(SPECIFIC_DEPLOYMENT), text("dep-1"));
    let error = call_error(
        test_harness
            .router
            .generic_call_blocking(VIDEO, executor(&test_harness), request)
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the specific_deployment argument is not a boolean"
    );
    assert!(lock(&test_harness.fakes.routing.sync_selections).is_empty());
}

#[tokio::test]
async fn blocking_rejects_a_non_text_endpoint() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), json("7"));
    let error = call_error(
        test_harness
            .router
            .generic_call_blocking(VIDEO, executor(&test_harness), request)
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the endpoint argument is not a string"
    );
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
    assert_eq!(counts(&test_harness.completion, DEPLOYMENT_MODEL).total, 1);
}

#[tokio::test]
async fn blocking_leaves_an_empty_endpoint_alone() {
    let test_harness = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), text(""));
    test_harness
        .router
        .generic_call_blocking(VIDEO, executor(&test_harness), request)
        .await
        .unwrap();
    let args = executor_args(&test_harness);
    assert_eq!(args.get(ENDPOINT), Some(&text("")));
}

include!("tests/messages.rs");
