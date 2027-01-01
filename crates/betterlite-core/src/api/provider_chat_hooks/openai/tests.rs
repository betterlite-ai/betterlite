#![cfg(test)]

use std::sync::Arc;

use betterlite_context::agentic_callback::AgenticCallback;
use betterlite_context::agentic_loop_plan::AgenticLoopPlan;
use rstest::rstest;

use super::run_openai_chat_hooks;
use crate::api::chat_agentic_loop::ChatLoopResult;
use crate::api::chat_agentic_loop::tests::support::{
    FakeContinuation, Fixture, capture, first_call, fixture, hook_failure, json_map, optional_text,
    raw, raw_text,
};
use crate::api::provider_chat_hooks::ProviderChatCall;
use crate::api::provider_chat_hooks::error::ProviderHookError;
use crate::api::provider_chat_hooks::tests::support::{
    ChatScript, ChatScripted, GATE_TOOLS, SECOND_ANSWER, followup_patch, gate_error_callback, keys,
    listed, plan_callback, run_callback, running,
};

const TWO_TOOLS: &str = r#"[{"type":"web_search_20250305","name":"web_search"},{"type":"function","function":{"name":"get_weather"}}]"#;

async fn run(
    fixture: &Fixture,
    callbacks: &[Arc<dyn AgenticCallback>],
    continuation: &FakeContinuation,
) -> Result<Option<ChatLoopResult>, ProviderHookError> {
    let chat = fixture.call();
    run_openai_chat_hooks(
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

#[tokio::test]
async fn a_running_gate_sends_the_run_patch_and_returns_its_answer() {
    let mut fixture = fixture();
    fixture.stream = true;
    fixture.kwargs = json_map(&[("metadata", r#"{"user":"u1"}"#)]);
    fixture.optional_params = json_map(&[("tools", TWO_TOOLS), ("tool_choice", r#""required""#)]);
    let callback = run_callback(Some(followup_patch(Some("openai/gpt-4o-mini"))));
    let continuation = answering();
    let result = run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert_eq!(optional_text(result), SECOND_ANSWER);
    let sent = first_call(&continuation);
    assert_eq!(sent.model, "openai/gpt-4o-mini");
    assert_eq!(sent.messages.len(), 1);
    assert_eq!(keys(&sent.params), ["temperature"]);
    assert_eq!(keys(&sent.kwargs), ["metadata"]);
    let records = callback.records();
    assert_eq!(callback.hooks(), ["gate", "run"]);
    assert_eq!(keys(&records[0].kwargs), ["metadata"]);
    assert_eq!(records[0].request_tools, 2);
    assert!(!records[0].stream);
    assert!(!records[1].stream);
    assert_eq!(
        keys(&records[1].kwargs),
        ["metadata", "custom_llm_provider"]
    );
    assert_eq!(
        raw_text(&records[1].kwargs, "custom_llm_provider").as_deref(),
        Some(r#""openai""#)
    );
    assert_eq!(
        raw_text(&records[1].tools, "tool_calls").as_deref(),
        Some(GATE_TOOLS)
    );
}

#[tokio::test]
async fn a_patch_kwarg_that_repeats_a_request_param_is_sent_as_given() {
    let mut fixture = fixture();
    fixture.optional_params = json_map(&[("temperature", "0.2"), ("tools", TWO_TOOLS)]);
    let mut patch = followup_patch(None);
    patch.optional_params = json_map(&[("max_tokens", "64")]);
    patch.kwargs = json_map(&[
        ("temperature", "0.9"),
        ("metadata", r#"{"tag":"followup"}"#),
    ]);
    let callback = run_callback(Some(patch));
    let continuation = answering();
    run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    let sent = first_call(&continuation);
    assert_eq!(keys(&sent.params), ["max_tokens"]);
    assert_eq!(keys(&sent.kwargs), ["temperature", "metadata"]);
    assert_eq!(
        raw_text(&sent.kwargs, "temperature").as_deref(),
        Some("0.9")
    );
}

#[tokio::test]
async fn a_patch_without_a_model_goes_out_with_the_original_model() {
    let fixture = fixture();
    let callback = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert_eq!(first_call(&continuation).model, "gpt-4o");
}

#[tokio::test]
async fn a_closed_gate_moves_to_the_next_callback() {
    let fixture = fixture();
    let closed = ChatScripted::new(ChatScript::default());
    let next = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let result = run(&fixture, &listed(&[&closed, &next]), &continuation)
        .await
        .unwrap();
    assert_eq!(optional_text(result), SECOND_ANSWER);
    assert_eq!(closed.hooks(), ["gate"]);
    assert_eq!(next.hooks(), ["gate", "run"]);
}

#[tokio::test]
async fn a_run_without_a_patch_ends_the_loop() {
    let fixture = fixture();
    let first = run_callback(None);
    let later = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let result = run(&fixture, &listed(&[&first, &later]), &continuation)
        .await
        .unwrap();
    assert!(result.is_none());
    assert!(later.hooks().is_empty());
    assert_eq!(continuation.call_count(), 0);
}

fn run_error_callback() -> Arc<ChatScripted> {
    ChatScripted::new(ChatScript {
        plan_override: false,
        gate: Some(Ok(running())),
        run: Some(Err(hook_failure("run boom"))),
        plan: None,
    })
}

fn no_messages_callback() -> Arc<ChatScripted> {
    let mut patch = followup_patch(None);
    patch.messages = None;
    run_callback(Some(patch))
}

#[rstest]
#[case::gate_error(gate_error_callback(), "callback test failed: gate boom")]
#[case::run_error(run_error_callback(), "callback test failed: run boom")]
#[case::no_messages(no_messages_callback(), "Agentic loop plan missing patched messages")]
#[tokio::test]
async fn a_hook_error_is_logged_and_the_next_callback_runs(
    #[case] failing: Arc<ChatScripted>,
    #[case] message: &str,
) {
    let fixture = fixture();
    let next = run_callback(Some(followup_patch(None)));
    let continuation = answering();
    let (logs, _guard) = capture();
    let result = run(&fixture, &listed(&[&failing, &next]), &continuation)
        .await
        .unwrap();
    assert_eq!(optional_text(result), SECOND_ANSWER);
    assert_eq!(continuation.call_count(), 1);
    assert_eq!(
        logs.messages(),
        [
            "LiteLLM.AgenticHooks: callbacks_count=2".to_owned(),
            "LiteLLM.AgenticHooks: tools_count=0".to_owned(),
            format!(
                "LiteLLM.AgenticHookError: Exception in agentic completion hooks for OpenAI: {message}"
            ),
        ]
    );
}

#[tokio::test]
async fn a_failed_send_leaves_the_first_answer() {
    let fixture = fixture();
    let callback = run_callback(Some(followup_patch(None)));
    let continuation = FakeContinuation::failing("upstream down");
    let (logs, _guard) = capture();
    let result = run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert!(result.is_none());
    assert_eq!(continuation.call_count(), 1);
    assert_eq!(
        logs.messages().last().map(String::as_str),
        Some(
            "LiteLLM.AgenticHookError: Exception in agentic completion hooks for OpenAI: upstream down"
        )
    );
}

#[tokio::test]
async fn no_ceiling_settings_or_plan_are_used() {
    let mut fixture = fixture();
    fixture.kwargs = json_map(&[
        ("_agentic_loop_depth", "7"),
        ("max_agentic_loops", r#""many""#),
        ("_agentic_loop_fingerprints", r#"["{\"tool_calls\":[]}"]"#),
    ]);
    let callback = ChatScripted::new(ChatScript {
        plan_override: true,
        gate: Some(Ok(running())),
        run: Some(Ok(Some(followup_patch(None)))),
        plan: Some(Ok(AgenticLoopPlan::default())),
    });
    let continuation = answering();
    let result = run(&fixture, &listed(&[&callback]), &continuation)
        .await
        .unwrap();
    assert_eq!(optional_text(result), SECOND_ANSWER);
    assert_eq!(callback.hooks(), ["gate", "run"]);
    assert_eq!(keys(&first_call(&continuation).kwargs), ["metadata"]);
}

#[tokio::test]
async fn no_callbacks_answer_none() {
    let mut fixture = fixture();
    fixture.optional_params = json_map(&[("tools", TWO_TOOLS)]);
    let continuation = answering();
    let (logs, _guard) = capture();
    let result = run(&fixture, &[], &continuation).await.unwrap();
    assert!(result.is_none());
    assert_eq!(
        logs.messages(),
        [
            "LiteLLM.AgenticHooks: callbacks_count=0",
            "LiteLLM.AgenticHooks: tools_count=2"
        ]
    );
}

#[tokio::test]
async fn tools_that_are_not_a_list_fail() {
    let mut fixture = fixture();
    fixture.optional_params = json_map(&[("tools", r#"{"name":"web_search"}"#)]);
    let callback = plan_callback(Ok(AgenticLoopPlan::default()));
    let outcome = run(&fixture, &listed(&[&callback]), &answering()).await;
    assert!(matches!(outcome, Err(ProviderHookError::Tools(_))));
    assert!(callback.hooks().is_empty());
}
