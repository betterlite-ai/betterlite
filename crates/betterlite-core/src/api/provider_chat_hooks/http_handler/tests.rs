#![cfg(test)]

use std::sync::Arc;

use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_loop_plan::AgenticLoopPlan;
use rstest::rstest;

use super::{HttpHookOutcome, run_http_chat_hooks};
use crate::api::chat_agentic_loop::ChatLoopResult;
use crate::api::chat_agentic_loop::safety::SafetyError;
use crate::api::chat_agentic_loop::settings::SettingsError;
use crate::api::chat_agentic_loop::tests::support::{
    FakeContinuation, Fixture, MODEL_RESPONSE, capture, first_call, fixture, hook_failure,
    json_map, patch, plan, raw, raw_text, response_text,
};
use crate::api::provider_chat_hooks::ProviderChatCall;
use crate::api::provider_chat_hooks::error::ProviderHookError;
use crate::api::provider_chat_hooks::tests::support::{
    ChatScript, ChatScripted, SECOND_ANSWER, followup_patch, gate_error_callback, keys, listed,
    plan_callback, run_callback,
};

const OVERRIDE_ANSWER: &str = r#"{"id":"chatcmpl-override","object":"chat.completion","created":3,"model":"gpt-4o","choices":[]}"#;

async fn run(
    fixture: &Fixture,
    callbacks: &[Arc<dyn AgenticCallback>],
    continuation: &FakeContinuation,
) -> Result<Option<HttpHookOutcome>, ProviderHookError> {
    let chat = fixture.call();
    run_http_chat_hooks(
        &ProviderChatCall {
            chat: &chat,
            callbacks,
        },
        continuation,
    )
    .await
}

fn answering() -> FakeContinuation {
    FakeContinuation::responding(ChatLoopResult::Response(raw(SECOND_ANSWER)))
}

fn loop_text(outcome: Option<HttpHookOutcome>) -> String {
    match outcome {
        Some(HttpHookOutcome::Loop(result)) => response_text(result),
        Some(HttpHookOutcome::FakeStream(_)) => panic!("expected a loop answer, got a fake stream"),
        None => panic!("expected a loop answer, got none"),
    }
}

fn hook_error<T>(outcome: Result<T, ProviderHookError>) -> ProviderHookError {
    match outcome {
        Ok(_) => panic!("expected the loop to fail"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn bad_settings_end_the_call_before_any_gate() {
    let mut fixture = fixture();
    fixture.kwargs = json_map(&[("_agentic_loop_depth", r#""deep""#)]);
    let callback = run_callback(Some(followup_patch(None)));
    let error = hook_error(run(&fixture, &listed(&[&callback]), &answering()).await);
    assert!(matches!(
        error,
        ProviderHookError::Settings(SettingsError::NotNumber { .. })
    ));
    assert!(callback.hooks().is_empty());
}

#[tokio::test]
async fn a_gate_error_is_logged_and_the_next_callback_runs() {
    let fixture = fixture();
    let failing = gate_error_callback();
    let next = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let (logs, _guard) = capture();
    let outcome = run(&fixture, &listed(&[&failing, &next]), &continuation)
        .await
        .unwrap();
    assert_eq!(loop_text(outcome), SECOND_ANSWER);
    assert_eq!(
        logs.messages(),
        [
            "LiteLLM.AgenticHookError: Exception in async_should_run_chat_completion_agentic_loop: callback test failed: gate boom"
        ]
    );
}

#[rstest]
#[case::at_the_ceiling(
    &[("_agentic_loop_depth", "3"), ("max_agentic_loops", "3")],
    SafetyError::MaxLoopsExceeded { max_loops: 3, model: "gpt-4o".to_owned() }
)]
#[case::repeated_calls(
    &[("_agentic_loop_fingerprints", r#"["{\"tool_calls\":[{\"function\":{\"name\":\"litellm_web_search\"},\"id\":\"call_1\"}]}"]"#)],
    SafetyError::RepeatedFingerprint
)]
#[tokio::test]
async fn safety_errors_end_the_call_outside_the_guard(
    #[case] kwargs: &[(&str, &str)],
    #[case] expected: SafetyError,
) {
    let mut fixture = fixture();
    fixture.kwargs = json_map(kwargs);
    let first = run_callback(Some(followup_patch(None)));
    let later = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let error = hook_error(run(&fixture, &listed(&[&first, &later]), &continuation).await);
    assert!(matches!(error, ProviderHookError::Safety(safety) if safety == expected));
    assert_eq!(first.hooks(), ["gate"]);
    assert!(later.hooks().is_empty());
    assert_eq!(continuation.call_count(), 0);
}

#[tokio::test]
async fn without_the_plan_override_the_run_patch_is_sent() {
    let mut fixture = fixture();
    fixture.stream = true;
    fixture.optional_params = json_map(&[("tool_choice", r#""required""#)]);
    let callback = run_callback(Some(followup_patch(Some("gpt-4o-mini"))));
    let continuation = answering();
    let outcome = run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert_eq!(loop_text(outcome), SECOND_ANSWER);
    let sent = first_call(&continuation);
    assert_eq!(sent.model, "gpt-4o-mini");
    assert_eq!(keys(&sent.params), ["temperature"]);
    assert_eq!(keys(&sent.kwargs), ["metadata"]);
    let records = callback.records();
    assert_eq!(callback.hooks(), ["gate", "run"]);
    assert!(records[0].stream);
    assert!(keys(&records[0].kwargs).is_empty());
    assert_eq!(keys(&records[1].kwargs), ["custom_llm_provider"]);
}

#[tokio::test]
async fn a_run_without_a_patch_ends_the_loop() {
    let fixture = fixture();
    let first = run_callback(None);
    let later = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let outcome = run(&fixture, &listed(&[&first, &later]), &continuation)
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert!(later.hooks().is_empty());
    assert_eq!(continuation.call_count(), 0);
}

fn overriding() -> AgenticLoopPlan {
    plan(None, Some(raw(OVERRIDE_ANSWER)), false, false)
}

fn terminating() -> AgenticLoopPlan {
    let mut stopped = plan(None, None, true, true);
    stopped.stop_reason = Some("done".to_owned());
    stopped
}

#[rstest]
#[case::response_override(overriding(), OVERRIDE_ANSWER, &[])]
#[case::terminate(
    terminating(),
    MODEL_RESPONSE,
    &["Agentic chat loop terminated by callback=chat-scripted reason=done"]
)]
#[tokio::test]
async fn a_finished_plan_answers_without_a_followup(
    #[case] finished: AgenticLoopPlan,
    #[case] expected: &str,
    #[case] logged: &[&str],
) {
    let fixture = fixture();
    let callback = plan_callback(Ok(finished));
    let continuation = answering();
    let (logs, _guard) = capture();
    let outcome = run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert_eq!(loop_text(outcome), expected);
    assert_eq!(logs.messages(), logged);
    assert_eq!(callback.hooks(), ["gate", "plan"]);
    assert_eq!(continuation.call_count(), 0);
}

#[rstest]
#[case::no_loop(Ok(plan(None, None, false, false)), None)]
#[case::not_a_chat_response(
    Ok(plan(None, Some(raw(r#"{"type":"message"}"#)), false, false)),
    Some("LiteLLM.AgenticHookError: Exception in chat completion agentic hooks: missing field")
)]
#[case::plan_error(
    Err(hook_failure("plan boom")),
    Some(
        "LiteLLM.AgenticHookError: Exception in chat completion agentic hooks: callback test failed: plan boom"
    )
)]
#[case::no_messages(
    Ok(plan(Some(patch(None)), None, false, true)),
    Some(
        "LiteLLM.AgenticHookError: Exception in chat completion agentic hooks: Agentic loop plan missing patched messages"
    )
)]
#[tokio::test]
async fn an_unfinished_plan_moves_to_the_next_callback(
    #[case] unfinished: Result<AgenticLoopPlan, AgenticHookError>,
    #[case] logged: Option<&str>,
) {
    let fixture = fixture();
    let first = plan_callback(unfinished);
    let next = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let (logs, _guard) = capture();
    let outcome = run(&fixture, &listed(&[&first, &next]), &continuation)
        .await
        .unwrap();
    assert_eq!(loop_text(outcome), SECOND_ANSWER);
    assert_eq!(first.hooks(), ["gate", "plan"]);
    let lines = logs.messages();
    assert_eq!(lines.len(), usize::from(logged.is_some()));
    assert!(logged.is_none_or(|prefix| lines[0].starts_with(prefix)));
}

#[tokio::test]
async fn a_plan_that_runs_the_loop_sends_the_followup() {
    let mut fixture = fixture();
    fixture.optional_params = json_map(&[("tool_choice", r#""required""#), ("temperature", "0.2")]);
    let mut followup = followup_patch(None);
    followup.optional_params = json_map(&[("temperature", "0.5")]);
    let callback = plan_callback(Ok(plan(Some(followup), None, false, true)));
    let continuation = answering();
    let outcome = run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert_eq!(loop_text(outcome), SECOND_ANSWER);
    let sent = first_call(&continuation);
    assert_eq!(sent.model, "openai/gpt-4o");
    assert_eq!(keys(&sent.params), ["tool_choice", "temperature"]);
    assert_eq!(
        raw_text(&sent.params, "temperature").as_deref(),
        Some("0.5")
    );
    assert_eq!(
        raw_text(&sent.kwargs, "_agentic_loop_depth").as_deref(),
        Some("1")
    );
    assert!(!sent.kwargs.contains_key("litellm_metadata"));
}

#[rstest]
#[case::websearch_flag("_websearch_interception_converted_stream", true)]
#[case::code_interpreter_flag("_code_interpreter_interception_converted_stream", false)]
#[case::headroom_flag("_headroom_interception_converted_stream", false)]
#[tokio::test]
async fn only_the_websearch_flag_turns_the_answer_into_a_fake_stream(
    #[case] flag: &str,
    #[case] converted: bool,
) {
    let mut fixture = fixture();
    fixture.kwargs = json_map(&[(flag, "true")]);
    let closed = ChatScripted::new(ChatScript::default());
    let (logs, _guard) = capture();
    let outcome = run(&fixture, &listed(&[&closed]), &answering())
        .await
        .unwrap();
    match outcome {
        Some(HttpHookOutcome::FakeStream(answer)) => {
            assert!(converted);
            assert_eq!(answer.get(), MODEL_RESPONSE);
            assert_eq!(
                logs.messages(),
                [
                    "WebSearchInterception: No tool call made, converting non-streaming chat completion to fake stream"
                ]
            );
        }
        Some(HttpHookOutcome::Loop(_)) => panic!("expected no loop answer"),
        None => assert!(!converted),
    }
}
