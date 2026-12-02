#![cfg(test)]

mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_core::api::messages_native_call::records::CallSettings;
use betterlite_core::api::passthrough_call::PassthroughBody;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_models::model_registration::JsonObject;
use secrecy::ExposeSecret as _;

use self::support::{
    DEPLOYMENT_MODEL, ExecutorAnswer, FakeStream, GROUP, Harness, MessagesAnswer, VIDEO, counts,
    deployment, harness, json, lock, object, parts, request, text,
};
use super::messages_stream::MessagesStream;
use super::ports::MessagesAttempt;
use super::session::resolved_session_model;
use super::{
    ANTHROPIC_MESSAGES, BLOCKING_FUNCTION, CACHING, CUSTOM_LLM_PROVIDER, ENDPOINT,
    GENERIC_FUNCTION, MESSAGES_ATTEMPT, MID_STREAM_CONTROLS_KEY, MODEL, ORIGINAL_GENERIC_FUNCTION,
    PLAIN_ATTEMPT, RouterGeneric, SESSION,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, GenericStream,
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

fn failed(error: GenericError) -> Box<GenericFailure> {
    match error {
        GenericError::Failed(failure) => failure,
        GenericError::UnknownCallType(call_type) => {
            panic!("the call failed on the unknown type {call_type}")
        }
    }
}

fn cause_message(error: GenericError) -> String {
    let failure = failed(error);
    failure.cause.to_string()
}

fn executor(h: &Harness) -> Arc<dyn GenericCallExecutor> {
    Arc::clone(&h.fakes.executor)
}

fn executor_args(h: &Harness) -> RequestMap {
    let calls = lock(&h.fakes.executor.calls);
    calls[0].args.clone()
}

fn run_request(h: &Harness) -> RequestMap {
    let runs = lock(&h.fakes.fallbacks.runs);
    runs[0].request.clone()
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
    let h = harness();
    let outcome = h
        .router
        .generic_call(GenericRequest {
            call_type: String::from(ANTHROPIC_MESSAGES),
            args: anthropic_request(),
        })
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    assert_eq!(lock(&h.fakes.entry.calls).len(), 1);
    assert_eq!(lock(&h.fakes.entry.calls)[0].0, ANTHROPIC_MESSAGES);
    assert_eq!(lock(&h.fakes.messages.inputs).len(), 1);
    let run = run_request(&h);
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(MESSAGES_ATTEMPT)));
    assert_eq!(
        run.get(MID_STREAM_CONTROLS_KEY).cloned(),
        Some(Json::Object(object(&[("num_retries", json("2"))])))
    );
}

#[tokio::test]
async fn dispatch_other_call_types_take_the_plain_generic_call() {
    let h = harness();
    let outcome = h
        .router
        .generic_call(GenericRequest {
            call_type: String::from(VIDEO),
            args: video_request(),
        })
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let run = run_request(&h);
    assert_eq!(run.get(MODEL), Some(&text(GROUP)));
    assert_eq!(run.get(ORIGINAL_GENERIC_FUNCTION), Some(&text(VIDEO)));
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(PLAIN_ATTEMPT)));
    assert_eq!(run.get(MID_STREAM_CONTROLS_KEY), None);
    assert!(lock(&h.fakes.entry.calls).is_empty());
    assert!(lock(&h.fakes.controls.calls).is_empty());
}

#[tokio::test]
async fn dispatch_an_unknown_call_type_is_unknown() {
    let h = harness();
    let error = call_error(
        h.router
            .generic_call(GenericRequest {
                call_type: String::from("realtime"),
                args: video_request(),
            })
            .await,
    );
    match error {
        GenericError::UnknownCallType(call_type) => assert_eq!(call_type, "realtime"),
        GenericError::Failed(_) => panic!("an unknown type is not a provider failure"),
    }
    assert!(lock(&h.fakes.fallbacks.runs).is_empty());
}

#[tokio::test]
async fn dispatch_a_duplicate_call_type_is_rejected() {
    let h = harness();
    let duplicate: Arc<dyn GenericCallExecutor> = Arc::clone(&h.fakes.executor);
    let error = RouterGeneric::new(
        parts(&h.fakes, h.completion.clone()),
        vec![(String::from(ANTHROPIC_MESSAGES), duplicate)],
    )
    .err()
    .unwrap();
    assert_eq!(error.0, ANTHROPIC_MESSAGES);
}

#[tokio::test]
async fn generic_fallbacks_sets_the_chain_keys_and_metadata() {
    let h = harness();
    let outcome = h
        .router
        .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let run = run_request(&h);
    assert_eq!(run.get(MODEL), Some(&text(GROUP)));
    assert_eq!(run.get(ORIGINAL_GENERIC_FUNCTION), Some(&text(VIDEO)));
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(PLAIN_ATTEMPT)));
    let updates = lock(&h.fakes.fallbacks.updates);
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].0, GROUP);
    assert_eq!(updates[0].1, "litellm_metadata");
}

#[tokio::test]
async fn generic_fallbacks_with_an_attempt_stores_the_controls() {
    let h = harness();
    let attempt: Arc<dyn MessagesAttempt> = Arc::clone(&h.fakes.attempt);
    let outcome = h
        .router
        .generic_call_with_attempt(VIDEO, executor(&h), attempt, video_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let run = run_request(&h);
    assert_eq!(run.get(ORIGINAL_FUNCTION), Some(&text(MESSAGES_ATTEMPT)));
    assert_eq!(
        run.get(MID_STREAM_CONTROLS_KEY).cloned(),
        Some(Json::Object(object(&[("num_retries", json("2"))])))
    );
    let calls = lock(&h.fakes.controls.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].get(ORIGINAL_FUNCTION),
        Some(&text(MESSAGES_ATTEMPT))
    );
    assert_eq!(lock(&h.fakes.attempt.requests).len(), 1);
}

#[tokio::test]
async fn generic_fallbacks_returns_the_walk_error_unchanged() {
    let h = harness();
    *lock(&h.fakes.fallbacks.run_error) =
        Some(GenericError::from(plain_error("the chain is down")));
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
            .await,
    );
    assert!(cause_message(error).contains("the chain is down"));
    assert!(lock(&h.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_builds_the_arguments_in_litellm_order() {
    let h = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), text("/model/my-group/invoke"));
    request.insert(
        String::from(SESSION),
        json(r#"{"model":"my-group","voice":"alloy"}"#),
    );
    let outcome = h
        .router
        .generic_call_with_fallbacks(VIDEO, executor(&h), request)
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let args = executor_args(&h);
    assert_eq!(args.get(MODEL), Some(&text(DEPLOYMENT_MODEL)));
    assert_eq!(args.get(CACHING), Some(&Json::Bool(true)));
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), Some(&text("openai")));
    assert_eq!(args.get(ENDPOINT), Some(&text("/v2/rewritten")));
    assert_eq!(args.get("compacted"), Some(&Json::Bool(true)));
    let expected_session = json(r#"{"model":"dep-deepseek","voice":"alloy"}"#);
    assert_eq!(args.get(SESSION), Some(&expected_session));
    let expected_info = Json::Object(deployment().model_info);
    assert_eq!(args.get("model_info"), Some(&expected_info));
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
    let rewrites = lock(&h.fakes.endpoints.rewrites);
    assert_eq!(rewrites.len(), 1);
    assert_eq!(rewrites[0].0, "/model/my-group/invoke");
    assert_eq!(rewrites[0].1, GROUP);
    assert_eq!(rewrites[0].2, DEPLOYMENT_MODEL);
    let updates = lock(&h.fakes.deployments.updates);
    assert_eq!(updates[0].1, GENERIC_FUNCTION);
}

#[tokio::test]
async fn generic_attempt_drops_the_helper_function_key_from_the_arguments() {
    let h = harness();
    h.router
        .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
        .await
        .unwrap();
    let args = executor_args(&h);
    assert_eq!(args.get(ORIGINAL_GENERIC_FUNCTION), None);
    assert_eq!(args.get(ORIGINAL_FUNCTION), Some(&text(PLAIN_ATTEMPT)));
}

#[tokio::test]
async fn generic_attempt_omits_the_provider_when_none_is_known() {
    let h = harness();
    *lock(&h.fakes.providers.provider) = None;
    h.router
        .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
        .await
        .unwrap();
    let args = executor_args(&h);
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), None);
}

#[tokio::test]
async fn generic_attempt_counts_total_and_success_by_deployment() {
    let h = harness();
    h.router
        .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
        .await
        .unwrap();
    let used = counts(&h.completion, DEPLOYMENT_MODEL);
    assert_eq!(used.total, 1);
    assert_eq!(used.success, 1);
    assert_eq!(used.fail, 0);
    assert_eq!(counts(&h.completion, GROUP).total, 0);
    assert_eq!(lock(&h.fakes.routing.selections).len(), 1);
}

#[tokio::test]
async fn generic_attempt_keeps_an_http_outcome() {
    let h = harness();
    *lock(&h.fakes.executor.answer) = ExecutorAnswer::Http(204);
    let outcome = h
        .router
        .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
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
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 1);
}

#[tokio::test]
async fn generic_attempt_stamps_and_counts_an_executor_error() {
    let h = harness();
    *lock(&h.fakes.executor.answer) = ExecutorAnswer::Error(plain_error("upstream broke"));
    let failure = failed(call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
            .await,
    ));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    assert!(cause_message(GenericError::Failed(failure)).contains("upstream broke"));
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 0);
    assert_eq!(lock(&h.fakes.stamps.stamped).len(), 1);
    assert_eq!(lock(&h.fakes.stamps.stamped)[0], GROUP);
}

#[tokio::test]
async fn generic_attempt_returns_a_selection_error_without_a_stamp() {
    let h = harness();
    *lock(&h.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
            .await,
    );
    assert!(failure(error).failed_deployment_id.is_none());
    assert!(lock(&h.fakes.stamps.stamped).is_empty());
    assert!(lock(&h.fakes.executor.calls).is_empty());
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_attempt_counts_and_stamps_a_compaction_failure() {
    let h = harness();
    *lock(&h.fakes.compaction.fail_with) = Some(RouterError::from("too long"));
    let failure = failed(call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
            .await,
    ));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).total, 1);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 0);
    assert!(lock(&h.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_passes_the_call_type_to_compaction() {
    let h = harness();
    h.router
        .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
        .await
        .unwrap();
    let calls = lock(&h.fakes.compaction.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, VIDEO);
}

#[tokio::test]
async fn generic_attempt_rejects_a_non_text_model_as_an_argument() {
    let h = harness();
    let request = request(&[("model", json("7")), ("prompt", text("a cat"))]);
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), request)
            .await,
    );
    assert_eq!(cause_message(error), "the model argument is not a string");
    assert_eq!(counts(&h.completion, GROUP).fail, 0);
    assert!(lock(&h.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_rejects_a_non_text_specific_deployment() {
    let h = harness();
    let mut request = video_request();
    request.insert(String::from("specific_deployment"), json("7"));
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), request)
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the specific_deployment argument is not a string"
    );
    assert!(lock(&h.fakes.routing.selections).is_empty());
}

#[tokio::test]
async fn generic_attempt_rejects_wrongly_typed_messages_fields() {
    let h = harness();
    let cases = [
        ("messages", json("7"), "the messages argument is not a list"),
        (
            "max_tokens",
            json("1.5"),
            "the max_tokens argument is not an integer",
        ),
        (
            "stop_sequences",
            json("[1]"),
            "the stop_sequences argument is not a list of strings",
        ),
        (
            "stream",
            text("yes"),
            "the stream argument is not a boolean",
        ),
        (
            "temperature",
            text("warm"),
            "the temperature argument is not a number",
        ),
        ("tools", text("x"), "the tools argument is not a list"),
        (
            "api_base",
            json("7"),
            "the api_base argument is not a string",
        ),
        ("api_key", json("7"), "the api_key argument is not a string"),
    ];
    for (field, value, message) in cases {
        let mut request = anthropic_request();
        request.insert(String::from(field), value);
        let error = call_error(h.router.anthropic_messages(request).await);
        assert_eq!(cause_message(error), message);
    }
}

#[tokio::test]
async fn generic_passthrough_calls_the_executor_after_a_failed_selection() {
    let h = harness();
    *lock(&h.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let mut request = video_request();
    request.insert(
        String::from("passthrough_on_no_deployment"),
        Json::Bool(true),
    );
    request.insert(String::from("specific_deployment"), text("dep-1"));
    request.insert(String::from(ENDPOINT), text("/model/my-group/invoke"));
    let outcome = h
        .router
        .generic_call_with_fallbacks(VIDEO, executor(&h), request)
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let args = executor_args(&h);
    assert_eq!(args.get("passthrough_on_no_deployment"), None);
    assert_eq!(args.get("specific_deployment"), None);
    assert_eq!(args.get(MODEL), Some(&text(GROUP)));
    assert_eq!(args.get(ENDPOINT), Some(&text("/model/my-group/invoke")));
    assert!(lock(&h.fakes.stamps.stamped).is_empty());
    assert_eq!(counts(&h.completion, GROUP).fail, 0);
}

#[tokio::test]
async fn generic_passthrough_counts_an_executor_error_without_a_stamp() {
    let h = harness();
    *lock(&h.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    *lock(&h.fakes.executor.answer) = ExecutorAnswer::Error(plain_error("upstream broke"));
    let mut request = video_request();
    request.insert(
        String::from("passthrough_on_no_deployment"),
        Json::Bool(true),
    );
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), request)
            .await,
    );
    assert!(failure(error).failed_deployment_id.is_none());
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert!(lock(&h.fakes.stamps.stamped).is_empty());
}

#[tokio::test]
async fn generic_passthrough_without_the_flag_returns_the_selection_error() {
    let h = harness();
    *lock(&h.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), video_request())
            .await,
    );
    assert!(cause_message(error).contains("no deployment"));
    assert!(lock(&h.fakes.executor.calls).is_empty());
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_passthrough_rejects_a_non_boolean_flag() {
    let h = harness();
    let mut request = video_request();
    request.insert(String::from("passthrough_on_no_deployment"), text("yes"));
    let error = call_error(
        h.router
            .generic_call_with_fallbacks(VIDEO, executor(&h), request)
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the passthrough_on_no_deployment argument is not a boolean"
    );
    assert!(lock(&h.fakes.routing.selections).is_empty());
    assert!(lock(&h.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn generic_refusal_raises_the_safeguard_error() {
    let h = harness();
    h.fakes.clients.give_slot.store(true, Ordering::SeqCst);
    *lock(&h.fakes.refusal.raises) = true;
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Response(refusal_body());
    let failure = failed(call_error(
        h.router.anthropic_messages(anthropic_request()).await,
    ));
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-1"));
    match failure.cause {
        FailureCause::Class(ErrorClass::ContentPolicyViolation(details)) => {
            assert_eq!(
                details.message,
                "Anthropic safeguard refusal (category: hate)."
            );
            assert_eq!(details.model.as_deref(), Some(GROUP));
            assert_eq!(details.provider.as_deref(), Some("anthropic"));
        }
        FailureCause::Class(_) | FailureCause::Passthrough(_) | FailureCause::Argument { .. } => {
            panic!("a refused answer raises the content policy error")
        }
    }
    let calls = lock(&h.fakes.refusal.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, ANTHROPIC_MESSAGES);
    assert_eq!(calls[0].1, GROUP);
    assert!(h.fakes.clients.released.load(Ordering::SeqCst));
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 0);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).total, 1);
}

#[tokio::test]
async fn generic_refusal_without_a_fallback_is_a_success() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Response(refusal_body());
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), refusal_body());
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 1);
    assert_eq!(lock(&h.fakes.refusal.calls).len(), 1);
}

#[tokio::test]
async fn generic_refusal_requires_the_stop_details_shape() {
    let h = harness();
    *lock(&h.fakes.refusal.raises) = true;
    *lock(&h.fakes.messages.answer) =
        MessagesAnswer::Response(json(r#"{"stop_reason":"refusal","stop_details":"none"}"#));
    h.router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 1);
}

#[tokio::test]
async fn generic_refusal_skips_a_non_json_outcome() {
    let h = harness();
    *lock(&h.fakes.refusal.raises) = true;
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec()]);
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(_) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 1);
    assert!(lock(&h.fakes.refusal.calls).is_empty());
}

#[tokio::test]
async fn generic_attempt_projects_the_messages_declared_fields() {
    let h = harness();
    let request = request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", json("64")),
        ("stream", Json::Bool(true)),
        ("temperature", json("0.5")),
        ("top_p", json("0.9")),
        ("top_k", json("5")),
        ("stop_sequences", json(r#"["stop"]"#)),
        ("tools", json(r#"[{"name":"lookup"}]"#)),
        ("tool_choice", json(r#"{"type":"auto"}"#)),
        ("system", text("be brief")),
        ("metadata", json(r#"{"user_id":"u1"}"#)),
        ("container", text("c-1")),
        ("thinking", json(r#"{"type":"enabled"}"#)),
        ("api_base", text("https://api.example")),
        ("api_key", text("sk-test")),
        ("client", json(r#"{"base_url":"https://client.example"}"#)),
        ("_litellm_messages_presanitized", Json::Bool(true)),
        ("hud", Json::Bool(true)),
    ]);
    let outcome = h.router.anthropic_messages(request).await.unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    let inputs = lock(&h.fakes.messages.inputs);
    let input = &inputs[0];
    assert_eq!(input.request.model, DEPLOYMENT_MODEL);
    assert_eq!(
        input.request.messages,
        vec![json(r#"{"role":"user","content":"hi"}"#)]
    );
    assert_eq!(input.request.max_tokens, Some(64));
    assert!(input.request.stream);
    assert_eq!(
        input.request.temperature.map(f64::to_bits),
        Some(0.5_f64.to_bits())
    );
    assert_eq!(
        input.request.top_p.map(f64::to_bits),
        Some(0.9_f64.to_bits())
    );
    assert_eq!(input.request.top_k, Some(5));
    assert_eq!(
        input.request.stop_sequences,
        Some(vec![String::from("stop")])
    );
    assert_eq!(
        input.request.tools,
        Some(vec![json(r#"{"name":"lookup"}"#)])
    );
    assert_eq!(input.request.tool_choice, Some(json(r#"{"type":"auto"}"#)));
    assert_eq!(input.request.system, Some(text("be brief")));
    assert_eq!(input.request.metadata, Some(json(r#"{"user_id":"u1"}"#)));
    assert_eq!(input.request.container, Some(text("c-1")));
    assert_eq!(input.request.thinking, Some(json(r#"{"type":"enabled"}"#)));
    assert_eq!(
        input.request.api_base.as_deref(),
        Some("https://api.example")
    );
    assert_eq!(input.request.custom_llm_provider.as_deref(), Some("openai"));
    let key = input.request.api_key.as_ref().expect("the api key is read");
    assert_eq!(key.expose_secret(), "sk-test");
    assert!(input.request.client.is_none());
    assert!(!input.request.presanitized);
    assert_eq!(input.settings, CallSettings::default());
    let marker = Json::Bool(true);
    assert_eq!(
        input.forwarded.get("_litellm_messages_presanitized"),
        Some(&marker)
    );
    assert_eq!(input.forwarded.get("hud"), Some(&marker));
    assert_eq!(input.forwarded.get(MODEL), None);
    assert_eq!(input.forwarded.get("api_key"), None);
    assert_eq!(input.forwarded.get("client"), None);
}

#[tokio::test]
async fn generic_attempt_defaults_absent_and_null_messages_fields() {
    let h = harness();
    let request = request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", Json::Null),
        ("metadata", Json::Null),
        ("stop_sequences", Json::Null),
        ("stream", Json::Null),
        ("system", Json::Null),
        ("temperature", Json::Null),
        ("thinking", Json::Null),
        ("tool_choice", Json::Null),
        ("tools", Json::Null),
        ("top_k", Json::Null),
        ("top_p", Json::Null),
        ("container", Json::Null),
        ("api_base", Json::Null),
        ("api_key", Json::Null),
    ]);
    let outcome = h.router.anthropic_messages(request).await.unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    let inputs = lock(&h.fakes.messages.inputs);
    let input = &inputs[0];
    assert!(!input.request.stream);
    assert_eq!(input.request.max_tokens, None);
    assert_eq!(input.request.metadata, None);
    assert_eq!(input.request.stop_sequences, None);
    assert_eq!(input.request.system, None);
    assert_eq!(input.request.temperature, None);
    assert_eq!(input.request.thinking, None);
    assert_eq!(input.request.tool_choice, None);
    assert_eq!(input.request.tools, None);
    assert_eq!(input.request.top_k, None);
    assert_eq!(input.request.top_p, None);
    assert_eq!(input.request.container, None);
    assert_eq!(input.request.api_base, None);
    assert!(input.request.api_key.is_none());
}

#[tokio::test]
async fn generic_attempt_bridges_the_messages_stream() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec(), b"bb".to_vec()]);
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(stream.hidden_params(), HiddenParams::new());
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), None);
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}

#[tokio::test]
async fn generic_attempt_closes_the_messages_stream() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec(), b"bb".to_vec()]);
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}

#[tokio::test]
async fn generic_attempt_maps_a_classified_stream_error() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::StreamError(plain_error("the stream broke"));
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    let error = stream.next_chunk().await.err().unwrap();
    assert!(cause_message(error).contains("the stream broke"));
}

#[tokio::test]
async fn generic_attempt_returns_a_messages_handler_error() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::Error(plain_error("bad messages"));
    let error = call_error(h.router.anthropic_messages(anthropic_request()).await);
    assert!(cause_message(error).contains("bad messages"));
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_attempt_maps_a_messages_none_answer_to_null() {
    let h = harness();
    *lock(&h.fakes.messages.answer) = MessagesAnswer::None;
    let outcome = h
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), Json::Null);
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

#[test]
fn session_ignores_values_that_are_not_objects() {
    let values = [
        None,
        Some(json("null")),
        Some(json(r#""alloy""#)),
        Some(json(r#"["alloy"]"#)),
    ];
    for session in &values {
        assert_eq!(
            resolved_session_model(session.as_ref(), DEPLOYMENT_MODEL),
            JsonObject::new()
        );
    }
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
    let h = harness();
    h.fakes.clients.give_slot.store(true, Ordering::SeqCst);
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), text("/model/my-group/invoke"));
    request.insert(String::from("specific_deployment"), text("dep-1"));
    let outcome = h
        .router
        .generic_call_blocking(VIDEO, executor(&h), request)
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"video-1"}"#));
    let args = executor_args(&h);
    assert_eq!(args.get(MODEL), Some(&text(DEPLOYMENT_MODEL)));
    assert_eq!(
        args.get(ENDPOINT),
        Some(&text("/model/dep-deepseek/invoke"))
    );
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), Some(&text("openai")));
    assert_eq!(args.get(CACHING), Some(&Json::Bool(true)));
    assert_eq!(args.get("specific_deployment"), None);
    assert!(args.get("compacted").is_none());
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
    let updates = lock(&h.fakes.fallbacks.updates);
    assert_eq!(updates[0].1, "litellm_metadata");
    let deployments = lock(&h.fakes.deployments.updates);
    assert_eq!(deployments.len(), 1);
    assert_eq!(deployments[0].1, BLOCKING_FUNCTION);
    let used = counts(&h.completion, DEPLOYMENT_MODEL);
    assert_eq!(used.total, 1);
    assert_eq!(used.success, 1);
    assert!(lock(&h.fakes.compaction.calls).is_empty());
    assert!(lock(&h.fakes.clients.slot_requests).is_empty());
    assert!(lock(&h.fakes.routing.selections).is_empty());
    assert_eq!(lock(&h.fakes.routing.sync_selections).len(), 1);
    assert_eq!(lock(&h.fakes.routing.sync_checks).len(), 1);
}

#[tokio::test]
async fn blocking_sends_a_null_provider_when_none_is_known() {
    let h = harness();
    *lock(&h.fakes.providers.provider) = None;
    h.router
        .generic_call_blocking(VIDEO, executor(&h), video_request())
        .await
        .unwrap();
    let args = executor_args(&h);
    assert_eq!(args.get(CUSTOM_LLM_PROVIDER), Some(&Json::Null));
}

#[tokio::test]
async fn blocking_counts_the_group_and_stamps_nothing() {
    let h = harness();
    *lock(&h.fakes.executor.answer) = ExecutorAnswer::Error(plain_error("upstream broke"));
    let error = call_error(
        h.router
            .generic_call_blocking(VIDEO, executor(&h), video_request())
            .await,
    );
    assert!(failure(error).failed_deployment_id.is_none());
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).success, 0);
    assert!(lock(&h.fakes.stamps.stamped).is_empty());
}

#[tokio::test]
async fn blocking_counts_a_selection_failure() {
    let h = harness();
    *lock(&h.fakes.routing.selection_error) = Some(RouterError::from("no deployment"));
    let error = call_error(
        h.router
            .generic_call_blocking(VIDEO, executor(&h), video_request())
            .await,
    );
    assert!(cause_message(error).contains("no deployment"));
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert!(lock(&h.fakes.executor.calls).is_empty());
}

#[tokio::test]
async fn blocking_rejects_a_non_text_endpoint() {
    let h = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), json("7"));
    let error = call_error(
        h.router
            .generic_call_blocking(VIDEO, executor(&h), request)
            .await,
    );
    assert_eq!(
        cause_message(error),
        "the endpoint argument is not a string"
    );
    assert_eq!(counts(&h.completion, GROUP).fail, 1);
    assert_eq!(counts(&h.completion, DEPLOYMENT_MODEL).total, 1);
}

#[tokio::test]
async fn blocking_leaves_an_empty_endpoint_alone() {
    let h = harness();
    let mut request = video_request();
    request.insert(String::from(ENDPOINT), text(""));
    h.router
        .generic_call_blocking(VIDEO, executor(&h), request)
        .await
        .unwrap();
    let args = executor_args(&h);
    assert_eq!(args.get(ENDPOINT), Some(&text("")));
}

#[test]
fn messages_stream_copies_the_hidden_params() {
    let mut source = FakeStream::default();
    source.hidden = object(&[("model_id", text("primary-dep"))]);
    let stream = MessagesStream::new(Box::new(source));
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("primary-dep"))])
    );
    assert!(!stream.fallback_headers_adopted);
}

#[test]
fn messages_stream_keeps_the_copied_hidden_params_after_adoption() {
    let mut source = FakeStream::default();
    source.hidden = object(&[("model_id", text("primary-dep"))]);
    let mut stream = MessagesStream::new(Box::new(source));
    let mut fallback = FakeStream::default();
    fallback.hidden = object(&[("model_id", text("fallback-dep"))]);
    stream.source = Box::new(fallback);
    stream.fallback_headers_adopted = true;
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("primary-dep"))])
    );
    assert!(stream.fallback_headers_adopted);
}

#[test]
fn messages_stream_reads_the_four_source_fields() {
    let mut source = FakeStream::default();
    source.buffered = true;
    source.chunks = Some(vec![json(r#"{"delta":"a"}"#)]);
    source.messages = Some(vec![json(r#"{"role":"assistant"}"#)]);
    source.model = Some(String::from("dep-deepseek"));
    let stream = MessagesStream::new(Box::new(source));
    assert!(stream.has_buffered_provider_output());
    let chunks = vec![json(r#"{"delta":"a"}"#)];
    assert_eq!(stream.chunks(), Some(chunks.as_slice()));
    let messages = vec![json(r#"{"role":"assistant"}"#)];
    assert_eq!(stream.messages(), Some(messages.as_slice()));
    assert_eq!(stream.model(), Some(DEPLOYMENT_MODEL));
}

#[test]
fn messages_stream_reports_none_when_the_source_has_none() {
    let stream = MessagesStream::new(Box::new(FakeStream::default()));
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), None);
    assert_eq!(stream.hidden_params(), HiddenParams::new());
}

#[tokio::test]
async fn messages_stream_forwards_the_source_chunks() {
    let mut source = FakeStream::default();
    source.items.push_back(b"aa".to_vec());
    source.items.push_back(b"bb".to_vec());
    let closed = Arc::clone(&source.closed);
    let mut stream = MessagesStream::new(Box::new(source));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    stream.close().await;
    assert!(closed.load(Ordering::SeqCst));
}
