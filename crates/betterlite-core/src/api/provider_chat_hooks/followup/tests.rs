#![cfg(test)]

use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap};
use rstest::rstest;

use super::{PlanFollowup, execute_plan};
use crate::api::chat_agentic_loop::ChatLoopResult;
use crate::api::chat_agentic_loop::error::ChatCallError;
use crate::api::chat_agentic_loop::settings::AgenticSettings;
use crate::api::chat_agentic_loop::tests::support::{
    FakeContinuation, Fixture, StopError, call_error, empty_stream, first_call, fixture, json_map,
    plan, raw, raw_text, response_text, tool_messages,
};
use crate::api::provider_chat_hooks::tests::support::{SECOND_ANSWER, followup_patch, keys};

const REQUEST_TOOLS: &str = r#"[{"type":"function","function":{"name":"litellm_web_search"}}]"#;

fn loop_settings() -> AgenticSettings {
    AgenticSettings {
        depth: 0,
        max_loops: 3,
        fingerprints: vec!["fp-0".to_owned()],
    }
}

async fn send(
    fixture: &Fixture,
    plan: &AgenticLoopPlan,
    continuation: &FakeContinuation,
) -> Result<ChatLoopResult, ChatCallError<StopError>> {
    let chat = fixture.call();
    let settings = loop_settings();
    execute_plan(&PlanFollowup {
        plan,
        chat: &chat,
        settings: &settings,
        fingerprint: "fp-1",
        continuation,
    })
    .await
}

fn answering() -> FakeContinuation {
    FakeContinuation::responding(ChatLoopResult::Response(raw(SECOND_ANSWER)))
}

#[tokio::test]
async fn a_plan_without_patched_messages_fails() {
    let continuation = answering();
    let error = call_error(send(&fixture(), &plan(None, None, false, true), &continuation).await);
    assert!(matches!(error, ChatCallError::MissingMessages));
    assert_eq!(
        error.to_string(),
        "Agentic loop plan missing patched messages"
    );
    assert_eq!(continuation.call_count(), 0);
}

#[rstest]
#[case::original_model(None, "openai/gpt-4o")]
#[case::patched_bare(Some("gpt-4o-mini"), "openai/gpt-4o-mini")]
#[case::patched_qualified(Some("azure/gpt-4o"), "azure/gpt-4o")]
#[tokio::test]
async fn the_model_gets_the_provider_prefix(#[case] patched: Option<&str>, #[case] expected: &str) {
    let continuation = answering();
    let followup = plan(Some(followup_patch(patched)), None, false, true);
    send(&fixture(), &followup, &continuation).await.unwrap();
    assert_eq!(first_call(&continuation).model, expected);
}

#[rstest]
#[case::patched_tools(true, r#"[{"type":"function","function":{"name":"get_weather"}}]"#)]
#[case::request_tools(false, REQUEST_TOOLS)]
#[tokio::test]
async fn params_lay_the_patch_over_the_request_and_keep_tool_choice(
    #[case] patch_tools: bool,
    #[case] expected_tools: &str,
) {
    let mut fixture = fixture();
    fixture.optional_params = json_map(&[
        ("temperature", "0.2"),
        ("tool_choice", r#""required""#),
        ("tools", REQUEST_TOOLS),
    ]);
    let mut patch = followup_patch(None);
    patch.optional_params = json_map(&[("temperature", "0.5"), ("max_tokens", "64")]);
    patch.tools = patch_tools.then(tool_messages);
    let continuation = answering();
    send(
        &fixture,
        &plan(Some(patch), None, false, true),
        &continuation,
    )
    .await
    .unwrap();
    let params = first_call(&continuation).params;
    assert_eq!(
        keys(&params),
        ["temperature", "tool_choice", "tools", "max_tokens"]
    );
    assert_eq!(raw_text(&params, "temperature").as_deref(), Some("0.5"));
    assert_eq!(
        raw_text(&params, "tool_choice").as_deref(),
        Some(r#""required""#)
    );
    assert_eq!(raw_text(&params, "tools").as_deref(), Some(expected_tools));
}

fn request_kwargs() -> JsonMap {
    json_map(&[
        ("metadata", r#"{"user":"u1"}"#),
        ("_websearch_interception_converted_stream", "true"),
        ("_compression_interception_active", "true"),
        ("_code_interpreter_interception_active", "true"),
        ("acompletion", "true"),
        ("litellm_logging_obj", r#""logging""#),
        ("custom_llm_provider", r#""openai""#),
        ("model_alias_map", "{}"),
        ("stream_response", "{}"),
        ("custom_prompt_dict", "{}"),
        ("temperature", "0.2"),
    ])
}

#[tokio::test]
async fn only_the_request_kwargs_are_filtered_before_build_agentic_followup_kwargs() {
    let mut fixture = fixture();
    fixture.optional_params = json_map(&[("temperature", "0.2")]);
    fixture.kwargs = request_kwargs();
    let mut patch = followup_patch(None);
    patch.kwargs = json_map(&[
        ("_websearch_interception_emit_native_blocks", "true"),
        ("acompletion", "true"),
    ]);
    let continuation = answering();
    send(
        &fixture,
        &plan(Some(patch), None, false, true),
        &continuation,
    )
    .await
    .unwrap();
    let kwargs = first_call(&continuation).kwargs;
    assert_eq!(
        keys(&kwargs),
        [
            "metadata",
            "_code_interpreter_interception_active",
            "_websearch_interception_emit_native_blocks",
            "acompletion",
            "_agentic_loop_depth",
            "_agentic_loop_fingerprints",
            "max_agentic_loops",
        ]
    );
    assert_eq!(
        raw_text(&kwargs, "_agentic_loop_depth").as_deref(),
        Some("1")
    );
    assert_eq!(
        raw_text(&kwargs, "_agentic_loop_fingerprints").as_deref(),
        Some(r#"["fp-0","fp-1"]"#)
    );
    assert_eq!(raw_text(&kwargs, "max_agentic_loops").as_deref(), Some("3"));
}

#[tokio::test]
async fn the_answer_comes_back_as_the_continuation_gave_it() {
    let stream = FakeContinuation::responding(ChatLoopResult::Stream(empty_stream()));
    let followup = plan(Some(followup_patch(None)), None, false, true);
    let streamed = send(&fixture(), &followup, &stream).await.unwrap();
    assert!(matches!(streamed, ChatLoopResult::Stream(_)));
    let continuation = answering();
    let answered = send(&fixture(), &followup, &continuation).await.unwrap();
    assert_eq!(response_text(answered), SECOND_ANSWER);
}

#[tokio::test]
async fn a_failed_send_is_returned() {
    let continuation = FakeContinuation::failing("upstream down");
    let followup = plan(Some(followup_patch(None)), None, false, true);
    let error = call_error(send(&fixture(), &followup, &continuation).await);
    assert!(matches!(
        error,
        ChatCallError::Completion(StopError {
            message: "upstream down"
        })
    ));
}
