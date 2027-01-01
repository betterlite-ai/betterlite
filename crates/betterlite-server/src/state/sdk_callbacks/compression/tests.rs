#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::agentic_callback::{AgenticCall, AgenticLoopCall, AgenticOverrides};
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::routes::CallType;
use betterlite_logging::registry::error::RegistryError;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;

use super::super::BuildInputs;
use super::super::list::SdkCallbackEntry;
use super::build;
use crate::routes::tests::state_for;

const SMALL_TRIGGER: &str = "litellm_settings:\n  compression_interception_params:\n    compression_trigger: 50\n    compression_target: 1\n";
const CALL_ID: &str = "call-compress-1";
const RETRIEVAL_TOOL: &str = "litellm_content_retrieve";

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

fn built(source: &str) -> Result<SdkCallbackEntry, RegistryError> {
    let config = loaded(source);
    let state = state_for(&config);
    build(&BuildInputs {
        config: &config,
        shared: &state.shared,
    })
}

fn converted<Source, Target>(source: &Source) -> Target
where
    Source: Serialize + ?Sized,
    Target: DeserializeOwned,
{
    serde_json::from_str(&serde_json::to_string(source).unwrap()).unwrap()
}

fn design_text() -> String {
    let lines: String = (0..60_u32)
        .map(|line| {
            format!(
                "Line {line}: the gateway retries a failed upstream call with exponential backoff and jitter.\n"
            )
        })
        .collect();
    format!("# design.md\n{lines}")
}

fn long_request() -> RequestMap {
    let design = serde_json::to_string(&design_text()).unwrap();
    serde_json::from_str(&format!(
        r#"{{"model": "claude-sonnet-4-20250514", "max_tokens": 256, "litellm_call_id": "{CALL_ID}", "messages": [{{"role": "user", "content": {design}}}, {{"role": "assistant", "content": "Noted."}}, {{"role": "user", "content": "What does the design say about retries?"}}]}}"#
    ))
    .unwrap()
}

fn message_content(message: &Json) -> &Json {
    let Json::Object(fields) = message else {
        panic!("a message is an object: {message:?}");
    };
    fields.get("content").unwrap()
}

fn tool_names(request: &RequestMap) -> Vec<String> {
    let Some(Json::List(tools)) = request.get("tools") else {
        return Vec::new();
    };
    tools
        .iter()
        .map(|tool| match tool {
            Json::Object(fields) => match fields.get("name") {
                Some(Json::Text(name)) => name.clone(),
                other => panic!("a tool names itself: {other:?}"),
            },
            other => panic!("a tool is an object: {other:?}"),
        })
        .collect()
}

async fn compressed(source: &str) -> (SdkCallbackEntry, RequestMap) {
    let entry = built(source).unwrap();
    let mut request = long_request();
    let outcome = entry
        .deployment
        .as_ref()
        .unwrap()
        .pre_call_deployment_hook(&mut request, Some(CallType::AnthropicMessages))
        .await
        .unwrap();
    assert!(outcome.is_none());
    (entry, request)
}

fn retrieval_response() -> Box<RawValue> {
    RawValue::from_string(format!(
        r#"{{"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-sonnet-4-20250514", "content": [{{"type": "tool_use", "id": "toolu_1", "name": "{RETRIEVAL_TOOL}", "input": {{"key": "design.md"}}}}], "stop_reason": "tool_use"}}"#
    ))
    .unwrap()
}

#[tokio::test]
async fn install_gives_one_entry_with_both_views_over_one_object() {
    let config = loaded("litellm_settings:\n  callbacks: [compression_interception]\n");
    let state = state_for(&config);
    let slot = &state.sdk_callbacks;
    slot.install(&config, &state.shared).unwrap();
    let list = slot.snapshot().unwrap();
    assert_eq!(list.names(), ["compression_interception"]);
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
    assert_eq!(agentic[0].callback_name(), "compression_interception");
}

#[tokio::test]
async fn overrides_name_should_run_and_build_plan_only() {
    let entry = built("").unwrap();
    assert_eq!(entry.name, "compression_interception");
    assert!(entry.pre_request.is_none());
    assert!(entry.search.is_none());
    assert_eq!(
        entry.agentic.unwrap().overrides(),
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: true,
            post_response: false,
            cleanup: false,
        }
    );
}

#[tokio::test]
async fn an_embedding_model_is_refused_at_startup() {
    let refused = built(
        "litellm_settings:\n  compression_interception_params:\n    embedding_model: text-embedding-3-small\n",
    );
    assert!(matches!(
        refused,
        Err(RegistryError::UnavailableAdapter { name }) if name == "compression_interception.embedding_model"
    ));
}

#[tokio::test]
async fn the_pre_call_view_compresses_a_long_history_and_adds_the_retrieval_tool() {
    let (_entry, request) = compressed(SMALL_TRIGGER).await;
    let Some(Json::List(messages)) = request.get("messages") else {
        panic!("the request keeps its messages");
    };
    assert_eq!(messages.len(), 3);
    assert!(matches!(
        message_content(&messages[0]),
        Json::Text(stub) if stub.starts_with("[Compressed: design.md ")
    ));
    assert_eq!(
        message_content(&messages[1]),
        &Json::Text("Noted.".to_owned())
    );
    assert_eq!(tool_names(&request), [RETRIEVAL_TOOL]);
    assert_eq!(
        request.get("litellm_call_id"),
        Some(&Json::Text(CALL_ID.to_owned()))
    );
}

#[rstest]
#[case::params_win_over_callback_settings(
    "litellm_settings:\n  compression_interception_params:\n    compression_trigger: 100000\ncallback_settings:\n  compression_interception:\n    compression_trigger: 50\n    compression_target: 1\n",
    false
)]
#[case::callback_settings_alone(
    "callback_settings:\n  compression_interception:\n    compression_trigger: 50\n    compression_target: 1\n",
    true
)]
#[case::defaults_keep_the_200000_trigger("", false)]
#[case::disabled(
    "litellm_settings:\n  compression_interception_params:\n    enabled: false\n    compression_trigger: 50\n",
    false
)]
#[tokio::test]
async fn the_settings_follow_litellm_precedence(#[case] source: &str, #[case] applied: bool) {
    let (_entry, request) = compressed(source).await;
    assert_eq!(request != long_request(), applied);
    assert_eq!(tool_names(&request).len(), usize::from(applied));
}

#[rstest]
#[case::chat(Some(CallType::Acompletion))]
#[case::responses(Some(CallType::Aresponses))]
#[tokio::test]
async fn the_pre_call_view_leaves_other_calls_alone(#[case] call_type: Option<CallType>) {
    let hook = built(SMALL_TRIGGER).unwrap().deployment.unwrap();
    let mut request = long_request();
    let outcome = hook
        .pre_call_deployment_hook(&mut request, call_type)
        .await
        .unwrap();
    assert!(outcome.is_none());
    assert_eq!(request, long_request());
}

#[tokio::test]
async fn the_agentic_view_answers_the_retrieval_call_from_the_same_cache() {
    let (entry, request) = compressed(SMALL_TRIGGER).await;
    let callback = entry.agentic.unwrap();
    let tools: Vec<FollowupMessage> = converted(request.get("tools").unwrap());
    let messages: Vec<FollowupMessage> = converted(request.get("messages").unwrap());
    let kwargs: JsonMap = converted(&request);
    let response = retrieval_response();
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: "claude-sonnet-4-20250514",
            messages: &messages,
            tools: Some(&tools),
            stream: false,
            custom_llm_provider: "anthropic",
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    assert!(gate.run);
    assert_eq!(
        gate.tools.get("tool_type").unwrap().get(),
        r#""compression_retrieval""#
    );
    let optional_params: JsonMap =
        serde_json::from_str(r#"{"max_tokens": 512, "temperature": 0.2}"#).unwrap();
    let plan = callback
        .build_agentic_loop_plan(&AgenticLoopCall {
            tools: &gate.tools,
            model: "claude-sonnet-4-20250514",
            messages: &messages,
            response: &response,
            optional_params: &optional_params,
            logging: None,
            stream: false,
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    assert!(plan.run_agentic_loop);
    let patch = plan.request_patch.unwrap();
    assert_eq!(patch.max_tokens, Some(512));
    assert_eq!(
        patch.optional_params.keys().collect::<Vec<_>>(),
        ["temperature"]
    );
    assert_eq!(
        patch.optional_params.get("temperature").unwrap().get(),
        "0.2"
    );
    let followup: Vec<Json> = converted(&patch.messages.unwrap());
    assert_eq!(followup.len(), 5);
    let Json::List(results) = message_content(&followup[4]) else {
        panic!("the follow-up ends with the tool results");
    };
    assert_eq!(message_content(&results[0]), &Json::Text(design_text()));
    assert_eq!(
        plan.metadata.get("call_id").unwrap().get(),
        format!(r#""{CALL_ID}""#)
    );
}

#[rstest]
#[case::no_tools(None)]
#[case::tools_without_retrieval(Some(
    r#"[{"name": "lookup", "input_schema": {"type": "object"}}]"#
))]
#[tokio::test]
async fn the_gate_skips_a_call_without_the_retrieval_tool(#[case] tools: Option<&str>) {
    let callback = built(SMALL_TRIGGER).unwrap().agentic.unwrap();
    let listed: Option<Vec<FollowupMessage>> =
        tools.map(|text| serde_json::from_str(text).unwrap());
    let response = retrieval_response();
    let gate = callback
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: "claude-sonnet-4-20250514",
            messages: &[],
            tools: listed.as_deref(),
            stream: false,
            custom_llm_provider: "anthropic",
            kwargs: &JsonMap::new(),
        })
        .await
        .unwrap();
    assert!(!gate.run);
    assert!(gate.tools.is_empty());
}
