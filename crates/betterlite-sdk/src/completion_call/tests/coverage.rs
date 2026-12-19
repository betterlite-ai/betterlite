use std::sync::Arc;

use betterlite_config::sections::openai_credentials::Settings;
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::chat_agentic_loop::{ChatContinuation, ChatLoopResult};
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_plans::ChatMcpPlanError;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_core::responses_bridge::ResponsesBridgeCapabilities as _;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::chunk::Chunk;
use futures_util::{StreamExt as _, stream};
use serde_json::value::RawValue;

use super::USER;
use super::support::{
    CheckingCallback, FakeFacts, FakeFoundry, FakeIds, Harness, RecordingTarget, args_from,
    chat_body, dig, json, prepared_call, request,
};
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::class_status;
use crate::call_wrapper::target::CallTarget as _;
use crate::completion_call::bridge_facts::ModelBridgeFacts;
use crate::completion_call::error::{CompletionCallError, into_call_error};
use crate::completion_call::fallbacks::run_fallbacks;
use crate::completion_call::ports::NoFoundryRules;
use crate::completion_call::request;
use crate::completion_call::target_async::provider_of;
use crate::completion_call::target_async::tail::chunk_outcome;
use crate::completion_request::args::JsonObject;
use crate::completion_request::call::{
    FallbackCall, ModelListCall, PreparedCall, PreparedCompletion,
};

// ---- target_ ----

#[test]
fn target_errors_carry_their_status() {
    let harness = Harness::new();
    let target = harness.target();
    let missing = into_call_error(
        &CompletionCallError::MissingMock,
        "gpt-4o",
        "",
        &target.redactor,
    );
    assert_eq!(class_status(&missing.class), Some(400));
    let no_fallback = into_call_error(
        &CompletionCallError::NoFallbackResponse,
        "gpt-4o",
        "",
        &target.redactor,
    );
    assert_eq!(class_status(&no_fallback.class), Some(500));
}

#[test]
fn target_mcp_failures_keep_their_status() {
    let harness = Harness::new();
    let target = harness.target();
    let loop_timeout =
        CompletionCallError::McpLoop(Box::new(ChatMcpError::Completion(ChatError::Timeout)));
    let mapped_loop = into_call_error(&loop_timeout, "gpt-4o", "", &target.redactor);
    assert_eq!(class_status(&mapped_loop.class), Some(408));
    let plan_limit = CompletionCallError::McpPlan(Box::new(ChatMcpPlanError::Limit(
        ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1,
        },
    )));
    let mapped_plan = into_call_error(&plan_limit, "gpt-4o", "", &target.redactor);
    assert_eq!(class_status(&mapped_plan.class), Some(400));
}

#[tokio::test]
async fn target_route_failure_keeps_its_status() {
    let harness = Harness::new();
    harness
        .chat
        .fails_with(ChatFailure::Route(ChatError::MissingApiKey));
    let target = harness.target();
    let call = request(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#));
    let error = target.call(call, None).await.unwrap_err();
    assert_eq!(class_status(&error.class), Some(401));
}

#[test]
fn target_call_id_comes_from_the_kwarg_or_the_id_source() {
    let mut call = PreparedCall::default();
    assert_eq!(request::call_id(&call, &FakeIds), "call-1");
    call.kwargs.insert(
        String::from("litellm_call_id"),
        Json::Text(String::from("given-id")),
    );
    assert_eq!(request::call_id(&call, &FakeIds), "given-id");
}

#[test]
fn target_names_the_completion_and_acompletion_entries() {
    let harness = Harness::new();
    assert_eq!(harness.target().name(), "completion");
    assert_eq!(harness.async_target().name(), "acompletion");
}

#[tokio::test]
async fn target_model_list_tries_the_next_deployment_after_an_empty_answer() {
    let harness = Harness::new();
    harness.chat.answers_null("empty-model");
    let target = harness.target();
    let deployments = vec![
        JsonObject::from([(
            String::from("model"),
            Json::Text(String::from("empty-model")),
        )]),
        JsonObject::from([(String::from("model"), Json::Text(String::from("gpt-4o")))]),
    ];
    let call = ModelListCall {
        deployments,
        args: args_from(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#)),
    };
    let outcome = Box::pin(target.run(PreparedCompletion::ModelList(call), &target, false, None))
        .await
        .unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("the second deployment answers");
    };
    assert_eq!(
        dig(&answer, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
}

#[tokio::test]
async fn target_model_list_keeps_litellms_deployment_parameter_leak() {
    let harness = Harness::new();
    harness.chat.answers_null("empty-model");
    let target = harness.target();
    let deployments = vec![
        JsonObject::from([
            (
                String::from("model"),
                Json::Text(String::from("empty-model")),
            ),
            (String::from("temperature"), json("0.4")),
        ]),
        JsonObject::from([(String::from("model"), Json::Text(String::from("gpt-4o")))]),
    ];
    let call = ModelListCall {
        deployments,
        args: args_from(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#)),
    };
    Box::pin(target.run(PreparedCompletion::ModelList(call), &target, false, None))
        .await
        .unwrap();
    let seen = harness.chat.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].body.contains("\"temperature\":0.4"),
        "{}",
        seen[1].body
    );
}

// ---- fallback_ ----

#[tokio::test]
async fn fallback_an_empty_answer_tries_the_next_entry() {
    let target = RecordingTarget::empty_then_ok();
    let args = args_from(&format!(r#"{{"model":"gpt-4o","messages":[{USER}]}}"#));
    let call = FallbackCall {
        fallbacks: vec![json(r#""gpt-3.5-turbo""#)],
        args,
    };
    let outcome = run_fallbacks(&target, call, None, &FakeIds).await.unwrap();
    assert_eq!(target.call_map().len(), 2);
    let CallOutcome::Response(answer) = outcome else {
        panic!("the fallback answers");
    };
    assert_eq!(dig(&answer, &["id"]), Some(&Json::Text(String::from("ok"))));
    let attempt = dig(
        &answer,
        &[
            "_hidden_params",
            "additional_headers",
            "x-litellm-attempted-fallbacks",
        ],
    );
    assert!(matches!(attempt, Some(Json::Number(number)) if number.as_u64() == Some(1)));
}

#[tokio::test]
async fn fallback_keeps_the_original_request_parameters() {
    let target = RecordingTarget::failing_then_ok(1);
    let args = args_from(&format!(
        r#"{{"model":"gpt-4o","messages":[{USER}],"temperature":0.3}}"#
    ));
    let call = FallbackCall {
        fallbacks: vec![json(r#""gpt-3.5-turbo""#)],
        args,
    };
    run_fallbacks(&target, call, None, &FakeIds).await.unwrap();
    let calls = target.call_map();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].contains_key("messages"));
    assert!(matches!(
        calls[0].get("temperature"),
        Some(Json::Number(number)) if number.as_f64() == Some(0.3_f64)
    ));
}

// ---- retry_ ----

#[tokio::test]
async fn retry_runs_the_completion_entry_and_the_async_entry() {
    let harness = Harness::new();
    let call = request(&format!(
        r#"{{"num_retries":1,"model":"gpt-4o","messages":[{USER}]}}"#
    ));
    let outcome = harness.target().retry(call, None).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("the completion entry answers");
    };
    assert_eq!(
        dig(&answer, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
    let async_call = request(&format!(
        r#"{{"num_retries":1,"model":"gpt-4o","messages":[{USER}]}}"#
    ));
    let async_outcome = harness
        .async_target()
        .retry(async_call, None)
        .await
        .unwrap();
    let CallOutcome::Response(second) = async_outcome else {
        panic!("the async entry answers");
    };
    assert_eq!(
        dig(&second, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
}

// ---- async_ ----

#[test]
fn async_provider_of_reads_the_prepared_call() {
    let mut call = prepared_call("");
    call.custom_llm_provider = Some(String::from("text-completion-openai"));
    let prepared = PreparedCompletion::Dispatch(call);
    assert_eq!(provider_of(&prepared), Some("text-completion-openai"));
}

#[tokio::test]
async fn async_fallbacks_answer_through_the_acompletion_entry() {
    let harness = Harness::new();
    harness.chat.answers_null("gpt-4o");
    let target = harness.async_target();
    let call = request(&format!(
        r#"{{"model":"gpt-4o","messages":[{USER}],"fallbacks":["gpt-4o-mini"]}}"#
    ));
    let outcome = target.call(call, None).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("the fallback answers a response");
    };
    assert_eq!(
        dig(&answer, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
    let attempt = dig(
        &answer,
        &[
            "_hidden_params",
            "additional_headers",
            "x-litellm-attempted-fallbacks",
        ],
    );
    assert!(matches!(attempt, Some(Json::Number(number)) if number.as_u64() == Some(1)));
}

#[tokio::test]
async fn async_continuation_answers_the_buffered_call() {
    let harness = Harness::new();
    let target = harness.async_target();
    let messages = vec![FollowupMessage(
        RawValue::from_string(String::from(USER)).unwrap(),
    )];
    let mut params = JsonMap::new();
    params.insert(
        String::from("temperature"),
        RawValue::from_string(String::from("0.2")).unwrap(),
    );
    let kwargs = JsonMap::new();
    let result = ChatContinuation::complete(&target, "gpt-4o", &messages, &params, &kwargs)
        .await
        .unwrap();
    let ChatLoopResult::Response(raw) = result else {
        panic!("a buffered continuation answers a response");
    };
    let answer: Json = serde_json::from_str(raw.get()).unwrap();
    assert_eq!(
        dig(&answer, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
}

#[tokio::test]
async fn async_continuation_streams_through_the_call() {
    let harness = Harness::new();
    let target = harness.async_target();
    let messages = vec![FollowupMessage(
        RawValue::from_string(String::from(USER)).unwrap(),
    )];
    let kwargs = JsonMap::new();
    harness.chat.streams(&[
        "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"he\"},\"finish_reason\":null}]}\n\n",
        "data: [DONE]\n\n",
    ]);
    let mut stream_params = JsonMap::new();
    stream_params.insert(
        String::from("stream"),
        RawValue::from_string(String::from("true")).unwrap(),
    );
    let stream_result =
        ChatContinuation::complete(&target, "gpt-4o", &messages, &stream_params, &kwargs)
            .await
            .unwrap();
    let ChatLoopResult::Stream(stream) = stream_result else {
        panic!("a streamed continuation answers a stream");
    };
    let chunks: Vec<Chunk> = stream.collect().await;
    assert_eq!(chunks.len(), 1);
    let encoded = serde_json::to_string(&chunks[0]).unwrap();
    assert!(encoded.contains("he"), "{encoded}");
}

#[tokio::test]
async fn async_agentic_loop_receives_the_call_details() {
    let mut harness = Harness::new();
    harness.callbacks.push(Arc::new(CheckingCallback {
        reply: chat_body("looped"),
    }));
    let target = harness.async_target();
    let call = request(&format!(
        r#"{{"model":"gpt-4o","messages":[{USER}],"temperature":0.2,"agentic_marker":"yes"}}"#
    ));
    let outcome = target.call(call, None).await.unwrap();
    let CallOutcome::Response(answer) = outcome else {
        panic!("the loop answers a response");
    };
    assert_eq!(
        dig(&answer, &["id"]),
        Some(&Json::Text(String::from("chatcmpl-agentic")))
    );
}

#[tokio::test]
async fn async_agentic_stream_result_becomes_the_chat_stream() {
    let chunk: Chunk = serde_json::from_str(
        r#"{"id":"chunk-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"he"},"finish_reason":null}]}"#,
    )
    .unwrap();
    let chunks_stream = stream::iter(vec![chunk]).boxed();
    let outcome = chunk_outcome(chunks_stream).await.unwrap();
    let CallOutcome::ChatStream(found) = outcome else {
        panic!("the loop's stream result answers a chat stream");
    };
    let Json::List(chunks) = found.model_response else {
        panic!("the chat stream holds its chunks");
    };
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        dig(&chunks[0], &["id"]),
        Some(&Json::Text(String::from("chunk-1")))
    );
}

// ---- bridge_facts_ ----

#[test]
fn bridge_facts_no_foundry_rules_keep_azure_ai_on_chat() {
    let facts = FakeFacts::default();
    let configured = FakeFoundry::default();
    let bridge = ModelBridgeFacts {
        facts: &facts,
        foundry: &configured,
        openai: Settings::default(),
        litellm_api_base: None,
    };
    assert!(!bridge.foundry_supports_responses("azure/gpt-5", None));
    assert!(!bridge.foundry_chat_rejects_tools("azure/gpt-5", None));
    let rules = NoFoundryRules;
    let no_rules = ModelBridgeFacts {
        facts: &facts,
        foundry: &rules,
        openai: Settings::default(),
        litellm_api_base: None,
    };
    assert!(!no_rules.foundry_supports_responses("azure/gpt-5", None));
    assert!(!no_rules.foundry_chat_rejects_tools("azure/gpt-5", None));
}
