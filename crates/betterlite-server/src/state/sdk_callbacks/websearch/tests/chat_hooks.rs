use std::sync::Arc;

use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{AgenticCall, AgenticCallback, AgenticLoopCall};
use betterlite_context::agentic_loop_plan::{JsonMap, get_text};
use betterlite_websearch::native_blocks::ResponseJson;
use rstest::rstest;
use serde_json::json;

use super::{
    ANTHROPIC_CALL, CHAT_CALL, CHAT_TOOLS, ENABLED, NATIVE_TOOL, ONE_MESSAGE, QUERY,
    RecordedSearches, built, listed, map, raw, recording,
};

const OPTIONAL: &str = r#"{"max_tokens": 12, "tool_choice": {"type": "function", "function": {"name": "litellm_web_search"}}, "tools": [{"type": "function", "function": {"name": "litellm_web_search"}}]}"#;
const HOOK_KWARGS: &str = r#"{"custom_llm_provider": "openai", "_websearch_interception_converted_stream": true, "metadata": {"user": "u1"}}"#;
const PARIS_CALLS: &str = r#"[{"id": "call_1", "type": "function", "name": "litellm_web_search", "input": {"query": "weather in paris"}, "function": {"name": "litellm_web_search", "arguments": {"query": "weather in paris"}}}]"#;
// the gate picked a call the response does not hold, so only the dict can name it
const ROME_GATE: &str = r#"{"tool_calls": [{"id": "call_rome", "type": "function", "name": "litellm_web_search", "input": {"query": "weather in rome"}, "function": {"name": "litellm_web_search", "arguments": {"query": "weather in rome"}}}], "tool_type": "websearch", "provider": "openai", "response_format": "openai"}"#;

async fn chat_gate(
    callback: &dyn AgenticCallback,
    body: &str,
    tools: &str,
    provider: &str,
    kwargs: &str,
) -> (bool, JsonMap) {
    let response = raw(body);
    let listed_tools = listed(tools);
    let gate = callback
        .should_run_chat_agentic_loop(&AgenticCall {
            response: &response,
            model: "gpt-4o-mini",
            messages: &[],
            tools: Some(listed_tools.as_slice()),
            stream: false,
            custom_llm_provider: provider,
            kwargs: &map(kwargs),
        })
        .await
        .unwrap();
    (gate.run, gate.tools)
}

fn paris_gate(format: Option<&str>) -> String {
    let mut dict =
        json!({"tool_calls": serde_json::from_str::<ResponseJson>(PARIS_CALLS).unwrap()});
    if let Some(name) = format {
        dict["response_format"] = json!(name);
    }
    dict.to_string()
}

#[tokio::test]
async fn chat_plan_override_is_reported() {
    assert!(built("").agentic.unwrap().overrides_chat_plan());
}

#[rstest]
#[case::chat_call(CHAT_CALL, CHAT_TOOLS, "openai", "{}", true)]
#[case::surface_in_kwargs_is_ignored(
    CHAT_CALL,
    CHAT_TOOLS,
    "openai",
    r#"{"_agentic_loop_api_surface": "responses"}"#,
    true
)]
#[case::disabled_provider(CHAT_CALL, CHAT_TOOLS, "bedrock", "{}", false)]
#[case::native_tool_only(CHAT_CALL, NATIVE_TOOL, "openai", "{}", false)]
#[case::anthropic_answer(ANTHROPIC_CALL, CHAT_TOOLS, "openai", "{}", false)]
#[tokio::test]
async fn chat_gate_reads_the_chat_surface(
    #[case] body: &str,
    #[case] tools: &str,
    #[case] provider: &str,
    #[case] kwargs: &str,
    #[case] run: bool,
) {
    let callback = built(ENABLED).agentic.unwrap();
    let (ran, dict) = chat_gate(callback.as_ref(), body, tools, provider, kwargs).await;
    assert_eq!(ran, run);
    let value = serde_json::to_value(&dict).unwrap();
    if run {
        let calls: ResponseJson = serde_json::from_str(PARIS_CALLS).unwrap();
        assert_eq!(
            value,
            json!({"tool_calls": calls, "tool_type": "websearch", "provider": "openai", "response_format": "openai"})
        );
    } else {
        assert_eq!(value, json!({}));
    }
}

#[tokio::test]
async fn chat_generic_gate_keeps_its_surface() {
    let callback = built(ENABLED).agentic.unwrap();
    let response = raw(CHAT_CALL);
    let tools = listed(CHAT_TOOLS);
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: "gpt-4o-mini",
            messages: &[],
            tools: Some(tools.as_slice()),
            stream: false,
            custom_llm_provider: "openai",
            kwargs: &map("{}"),
        })
        .await
        .unwrap();
    assert!(!gate.run);
}

async fn chat_patch(
    searches: &Arc<RecordedSearches>,
    tools: &str,
    plan: bool,
) -> Result<ResponseJson, AgenticHookError> {
    let callback = recording(searches);
    let response = raw(CHAT_CALL);
    let messages = listed(ONE_MESSAGE);
    let dict = map(tools);
    let optional_params = map(OPTIONAL);
    let kwargs = map(HOOK_KWARGS);
    let call = AgenticLoopCall {
        tools: &dict,
        model: "gpt-4o-mini",
        messages: &messages,
        response: &response,
        optional_params: &optional_params,
        logging: None,
        stream: false,
        kwargs: &kwargs,
    };
    if plan {
        let loop_plan = callback.build_chat_agentic_loop_plan(&call).await?;
        assert!(loop_plan.run_agentic_loop);
        let format = get_text(&dict, "response_format");
        assert_eq!(
            serde_json::to_value(&loop_plan.metadata).unwrap(),
            json!({"tool_type": "websearch", "response_format": format.as_deref().unwrap_or("openai")})
        );
        return Ok(serde_json::to_value(loop_plan.request_patch.unwrap()).unwrap());
    }
    let patch = callback.run_chat_agentic_loop(&call).await?.unwrap();
    Ok(serde_json::to_value(patch).unwrap())
}

fn assert_followup_messages(patch: &ResponseJson, call_id: &str) {
    assert_eq!(patch["model"], json!("openai/gpt-4o-mini"));
    let messages = patch["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0], json!({"role": "user", "content": QUERY}));
    assert_eq!(messages[1]["role"], json!("assistant"));
    assert_eq!(messages[1]["tool_calls"][0]["id"], json!(call_id));
    assert_eq!(messages[2]["role"], json!("tool"));
    assert_eq!(messages[2]["tool_call_id"], json!(call_id));
    assert!(messages[2].to_string().contains("Paris: sunny, 21C"));
    assert_eq!(patch["kwargs"], json!({"metadata": {"user": "u1"}}));
    assert_eq!(patch["tools"], json!(null));
    assert_eq!(patch["max_tokens"], json!(null));
    assert_eq!(
        patch["optional_params"],
        json!({"max_tokens": 12, "tools": [{"type": "function", "function": {"name": "litellm_web_search"}}]})
    );
}

#[tokio::test]
async fn chat_run_returns_the_legacy_followup_without_tool_choice() {
    let searches = Arc::new(RecordedSearches::default());
    let patch = chat_patch(&searches, &paris_gate(Some("openai")), false).await;
    assert_eq!(searches.recorded(), [QUERY]);
    assert_followup_messages(&patch.unwrap(), "call_1");
}

#[tokio::test]
async fn chat_plan_patches_the_messages_through_the_chat_builder() {
    let searches = Arc::new(RecordedSearches::default());
    let patch = chat_patch(&searches, &paris_gate(Some("openai")), true).await;
    assert_eq!(searches.recorded(), [QUERY]);
    assert_followup_messages(&patch.unwrap(), "call_1");
}

#[rstest]
#[case::run(false)]
#[case::plan(true)]
#[tokio::test]
async fn chat_hooks_default_the_response_format_to_openai(#[case] plan: bool) {
    let searches = Arc::new(RecordedSearches::default());
    let patch = chat_patch(&searches, &paris_gate(None), plan).await;
    assert_eq!(searches.recorded(), [QUERY]);
    assert_followup_messages(&patch.unwrap(), "call_1");
}

#[rstest]
#[case::run(false)]
#[case::plan(true)]
#[tokio::test]
async fn chat_hooks_use_the_format_from_the_gate(#[case] plan: bool) {
    let searches = Arc::new(RecordedSearches::default());
    let gate = paris_gate(Some("anthropic"));
    let patch = chat_patch(&searches, &gate, plan).await.unwrap();
    let messages = patch["messages"].as_array().unwrap();
    assert_eq!(messages[1]["content"][0]["type"], json!("tool_use"));
    assert_eq!(messages[2]["role"], json!("user"));
    assert_eq!(messages[2]["content"][0]["tool_use_id"], json!("call_1"));
}

#[rstest]
#[case::run(false)]
#[case::plan(true)]
#[tokio::test]
async fn chat_hooks_search_the_calls_the_gate_picked(#[case] plan: bool) {
    let searches = Arc::new(RecordedSearches::default());
    let patch = chat_patch(&searches, ROME_GATE, plan).await;
    assert_eq!(searches.recorded(), ["weather in rome"]);
    assert_followup_messages(&patch.unwrap(), "call_rome");
}

#[rstest]
#[case::run(false)]
#[case::plan(true)]
#[tokio::test]
async fn chat_hooks_without_tool_calls_fail(#[case] plan: bool) {
    let searches = Arc::new(RecordedSearches::default());
    let failed = chat_patch(&searches, r#"{"response_format": "openai"}"#, plan).await;
    let Err(AgenticHookError::Failed { message, .. }) = failed else {
        panic!("a tools dict without tool_calls must fail");
    };
    assert_eq!(
        message,
        "the chat agentic loop's tools dict has no tool_calls"
    );
    assert!(searches.recorded().is_empty());
}
