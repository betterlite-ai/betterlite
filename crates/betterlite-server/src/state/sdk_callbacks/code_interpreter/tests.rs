#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::agentic_callback::{AgenticCall, AgenticOverrides};
use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_openai::code_execution_records::CallDialect;
use betterlite_openai::code_execution_records::CodeExecutionToolCall;
use betterlite_openai::code_execution_records::tool_shapes::function_tool;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use serde_json::value::RawValue;

use super::super::BuildInputs;
use super::super::list::SdkCallbackEntry;
use super::build;
use crate::routes::tests::state_for;

const ACTIVE_KEY: &str = "_code_interpreter_interception_active";
const NATIVE_TOOLS: &str = r#"{"model": "openai/gpt-4o-mini", "tools": [{"type": "code_interpreter", "container": {"type": "auto"}}, {"type": "function", "function": {"name": "lookup"}}]}"#;

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

fn entry(source: &str) -> SdkCallbackEntry {
    let config = loaded(source);
    let state = state_for(&config);
    build(&BuildInputs {
        config: &config,
        shared: &state.shared,
    })
    .unwrap()
}

fn request(text: &str) -> RequestMap {
    serde_json::from_str(text).unwrap()
}

fn raw(text: &str) -> Box<RawValue> {
    RawValue::from_string(text.to_owned()).unwrap()
}

#[tokio::test]
async fn install_gives_one_entry_with_both_views_over_one_object() {
    let config = loaded("litellm_settings:\n  callbacks: [code_interpreter_interception]\n");
    let state = state_for(&config);
    let slot = &state.sdk_callbacks;
    slot.install(&config, &state.shared).unwrap();
    let list = slot.snapshot().unwrap();
    assert_eq!(list.names(), ["code_interpreter_interception"]);
    let deployment = list.deployment_hooks();
    let agentic = list.agentic_callbacks();
    assert_eq!(deployment.len(), 1);
    assert_eq!(agentic.len(), 1);
    assert!(ptr::addr_eq(
        Arc::as_ptr(&deployment[0]),
        Arc::as_ptr(&agentic[0])
    ));
    assert!(list.pre_request_hooks().is_empty());
    assert!(list.search_short_circuits().is_empty());
    assert_eq!(agentic[0].callback_name(), "code_interpreter_interception");
}

#[tokio::test]
async fn overrides_name_the_four_hooks() {
    let built = entry("");
    assert_eq!(built.name, "code_interpreter_interception");
    assert!(built.pre_request.is_none());
    assert!(built.search.is_none());
    assert_eq!(
        built.agentic.unwrap().overrides(),
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: true,
            post_response: true,
            cleanup: true,
        }
    );
}

#[rstest]
#[case::chat(CallType::Acompletion, CallDialect::ChatCompletion)]
#[case::sync_chat(CallType::Completion, CallDialect::ChatCompletion)]
#[case::responses(CallType::Aresponses, CallDialect::Responses)]
#[case::sync_responses(CallType::Responses, CallDialect::Responses)]
#[tokio::test]
async fn the_pre_call_view_swaps_the_native_tool(
    #[case] call_type: CallType,
    #[case] dialect: CallDialect,
) {
    let hook = entry("").deployment.unwrap();
    let mut original = request(NATIVE_TOOLS);
    let rewritten = hook
        .pre_call_deployment_hook(&mut original, Some(call_type))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rewritten.get(ACTIVE_KEY), Some(&Json::Bool(true)));
    let expected = request(r#"{"type": "function", "function": {"name": "lookup"}}"#);
    assert_eq!(
        serde_json::to_value(rewritten.get("tools")).unwrap(),
        serde_json::to_value((function_tool(dialect), expected)).unwrap()
    );
    assert!(matches!(
        rewritten.get("_code_interpreter_interception_sandbox_key"),
        Some(Json::Text(key)) if key.len() == 32
    ));
}

#[rstest]
#[case::embedding(Some(CallType::Aembedding))]
#[case::messages(Some(CallType::AanthropicMessages))]
#[case::unknown(None)]
#[tokio::test]
async fn the_pre_call_view_leaves_other_calls_alone(#[case] call_type: Option<CallType>) {
    let hook = entry("").deployment.unwrap();
    let mut original = request(NATIVE_TOOLS);
    let outcome = hook
        .pre_call_deployment_hook(&mut original, call_type)
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert_eq!(original, request(NATIVE_TOOLS));
}

#[tokio::test]
async fn a_disabled_interception_leaves_the_tool_but_strips_client_markers() {
    let hook =
        entry("litellm_settings:\n  code_interpreter_interception_params:\n    enabled: false\n")
            .deployment
            .unwrap();
    let mut original = request(
        r#"{"model": "gpt-4o-mini", "_code_interpreter_interception_active": true, "tools": [{"type": "code_interpreter"}]}"#,
    );
    let outcome = hook
        .pre_call_deployment_hook(&mut original, Some(CallType::Acompletion))
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert_eq!(
        original,
        request(r#"{"model": "gpt-4o-mini", "tools": [{"type": "code_interpreter"}]}"#)
    );
}

#[rstest]
#[case::responses(
    r#"{"output": [{"type": "function_call", "name": "litellm_code_execution", "call_id": "call_1", "arguments": "{\"code\": \"print(1)\"}"}]}"#,
    "",
    None
)]
#[case::chat(
    r#"{"id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini", "choices": [{"index": 0, "message": {"role": "assistant", "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "litellm_code_execution", "arguments": "{\"code\": \"print(1)\"}"}}]}}]}"#,
    r#", "_agentic_loop_api_surface": "chat_completions""#,
    Some("call_1")
)]
#[tokio::test]
async fn the_gate_runs_for_a_code_execution_call(
    #[case] response: &str,
    #[case] surface: &str,
    #[case] id: Option<&str>,
) {
    let callback = entry("").agentic.unwrap();
    let kwargs: JsonMap =
        serde_json::from_str(&format!(r#"{{"{ACTIVE_KEY}": true{surface}}}"#)).unwrap();
    let response = raw(response);
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: "gpt-4o-mini",
            messages: &[],
            tools: None,
            stream: false,
            custom_llm_provider: "openai",
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    assert!(gate.run);
    let calls: Vec<CodeExecutionToolCall> =
        serde_json::from_str(gate.tools.get("tool_calls").unwrap().get()).unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "litellm_code_execution");
    assert_eq!(calls[0].arguments, r#"{"code": "print(1)"}"#);
    assert_eq!(calls[0].id.as_deref(), id);
}

#[rstest]
#[case::inactive(r#"{}"#)]
#[case::inactive_false(r#"{"_code_interpreter_interception_active": false}"#)]
#[tokio::test]
async fn the_gate_skips_a_call_the_hook_did_not_mark(#[case] kwargs: &str) {
    let callback = entry("").agentic.unwrap();
    let kwargs: JsonMap = serde_json::from_str(kwargs).unwrap();
    let response = raw(
        r#"{"output": [{"type": "function_call", "name": "litellm_code_execution", "call_id": "call_1", "arguments": ""}]}"#,
    );
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: "gpt-4o-mini",
            messages: &[],
            tools: None,
            stream: false,
            custom_llm_provider: "openai",
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    assert!(!gate.run);
    assert!(gate.tools.is_empty());
}
