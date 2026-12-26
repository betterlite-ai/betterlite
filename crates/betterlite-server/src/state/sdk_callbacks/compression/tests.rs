#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::addr_eq;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{FollowupMessage, JsonMap};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use rstest::rstest;
use serde_json::value::{RawValue, to_raw_value};

use super::error::BuildError;
use crate::routes::tests::state_for;
use crate::server::ServerError;
use crate::state::sdk_callbacks::error::SdkCallbackError;
use crate::state::sdk_callbacks::list::SdkCallbackList;

const LISTED: &str = "litellm_settings:\n  callbacks: [compression_interception]\n  compression_interception_params:\n    compression_trigger: 100\n";
const RETRIEVE: &str = "litellm_content_retrieve";
const MODEL: &str = "gpt-4o";
const GARDEN: &str = "Every spring the community garden opens its gates and the volunteers turn the soil in the raised beds and plant rows of beans peas lettuce and carrots while the older members show the children how deep to press each seed and how much water the young shoots need on a warm afternoon and by midsummer the paths between the beds are lined with marigolds and sunflowers that lean over the fence toward the street where neighbours stop to talk about the weather and swap cuttings and jars of honey from the hives that stand at the far end of the plot beside the compost bins and the old shed";
const RIVER: &str = "The river starts as a thin stream high in the hills and gathers water from springs and melting snow as it runs down through pine woods and open meadows past farms and stone bridges until it widens into a slow brown current that carries barges loaded with timber and grain toward the coast where it spreads into a broad estuary full of reeds and mud banks that shelter wading birds through the winter months and the tides push salt water far upstream twice a day so the fishermen who work the channels must know every bend and sandbar by heart";

fn load(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

fn installed(source: &str) -> Arc<SdkCallbackList> {
    let config = load(source);
    let state = state_for(&config);
    state.sdk_callbacks.install(&config, &state.shared).unwrap();
    state.sdk_callbacks.snapshot().unwrap()
}

fn long_request() -> RequestMap {
    serde_json::from_str(&format!(
        r#"{{
        "model": "{MODEL}",
        "max_tokens": 64,
        "messages": [
            {{"role": "user", "content": "{GARDEN}"}},
            {{"role": "assistant", "content": "Noted."}},
            {{"role": "user", "content": "{RIVER}"}},
            {{"role": "assistant", "content": "Noted."}},
            {{"role": "user", "content": "What is the capital of France?"}}
        ]
    }}"#
    ))
    .unwrap()
}

fn retrieval_response() -> Box<RawValue> {
    RawValue::from_string(format!(
        r#"{{"content": [{{"type": "tool_use", "id": "toolu_retrieve", "name": "{RETRIEVE}", "input": {{"key": "message_0"}}}}]}}"#
    ))
    .unwrap()
}

async fn compressed_request(list: &SdkCallbackList) -> RequestMap {
    let mut request = long_request();
    let replaced = list.deployment_hooks()[0]
        .pre_call_deployment_hook(&mut request, Some(CallType::AnthropicMessages))
        .await
        .unwrap();
    assert!(replaced.is_none());
    request
}

struct OpenedGate {
    response: Box<RawValue>,
    kwargs: JsonMap,
    gate: AgenticGate,
}

async fn retrieval_gate(list: &SdkCallbackList) -> OpenedGate {
    let request = compressed_request(list).await;
    let Some(Json::List(request_tools)) = request.get("tools") else {
        panic!("the retrieval tool was not added");
    };
    let tools: Vec<FollowupMessage> = request_tools
        .iter()
        .map(|tool| FollowupMessage(to_raw_value(tool).unwrap()))
        .collect();
    let mut kwargs = JsonMap::new();
    kwargs.insert(
        String::from("litellm_call_id"),
        to_raw_value(request.get("litellm_call_id").unwrap()).unwrap(),
    );
    let response = retrieval_response();
    let gate = list.agentic_callbacks()[0]
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: MODEL,
            messages: &[],
            tools: Some(&tools),
            stream: false,
            custom_llm_provider: "anthropic",
            kwargs: &kwargs,
        })
        .await
        .unwrap();
    OpenedGate {
        response,
        kwargs,
        gate,
    }
}

#[tokio::test]
async fn install_builds_one_entry_with_two_views_over_one_object() {
    let list = installed(LISTED);
    assert_eq!(list.names(), ["compression_interception"]);
    let deployment = list.deployment_hooks();
    let agentic = list.agentic_callbacks();
    assert_eq!(deployment.len(), 1);
    assert_eq!(agentic.len(), 1);
    assert!(list.pre_request_hooks().is_empty());
    assert!(list.search_short_circuits().is_empty());
    assert!(addr_eq(
        Arc::as_ptr(&deployment[0]),
        Arc::as_ptr(&agentic[0])
    ));
}

#[rstest]
#[case::params_disable_over_the_entry(
    "litellm_settings:\n  callbacks: [compression_interception]\n  compression_interception_params:\n    enabled: false\ncallback_settings:\n  compression_interception:\n    enabled: true\n",
    false
)]
#[case::params_enable_over_the_entry(
    "litellm_settings:\n  callbacks: [compression_interception]\n  compression_interception_params:\n    enabled: true\ncallback_settings:\n  compression_interception:\n    enabled: false\n",
    true
)]
#[case::the_entry_alone(
    "litellm_settings:\n  callbacks: [compression_interception]\ncallback_settings:\n  compression_interception:\n    enabled: false\n",
    false
)]
#[tokio::test]
async fn litellm_settings_params_win_over_the_callback_entry(
    #[case] source: &str,
    #[case] runs: bool,
) {
    let list = installed(source);
    let response = retrieval_response();
    let tools = [FollowupMessage(
        RawValue::from_string(format!(r#"{{"type": "custom", "name": "{RETRIEVE}"}}"#)).unwrap(),
    )];
    let gate = list.agentic_callbacks()[0]
        .should_run_agentic_loop(&AgenticCall {
            response: &response,
            model: MODEL,
            messages: &[],
            tools: Some(&tools),
            stream: false,
            custom_llm_provider: "anthropic",
            kwargs: &JsonMap::new(),
        })
        .await
        .unwrap();
    assert_eq!(gate.run, runs);
}

#[tokio::test]
async fn overrides_name_the_gate_and_the_plan_only() {
    let list = installed(LISTED);
    assert_eq!(
        list.agentic_callbacks()[0].overrides(),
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
async fn a_long_history_gets_stubs_and_the_retrieval_tool() {
    let list = installed(LISTED);
    let request = compressed_request(&list).await;
    assert_ne!(request.get("messages"), long_request().get("messages"));
    let Some(Json::List(tools)) = request.get("tools") else {
        panic!("the retrieval tool was not added");
    };
    assert!(matches!(
        tools.as_slice(),
        [Json::Object(tool)] if tool.get("name") == Some(&Json::Text(RETRIEVE.to_owned()))
    ));
    assert!(matches!(
        request.get("litellm_call_id"),
        Some(Json::Text(_))
    ));
}

#[tokio::test]
async fn a_short_history_goes_upstream_untouched() {
    let list = installed(LISTED);
    let original: RequestMap = serde_json::from_str(&format!(
        r#"{{"model": "{MODEL}", "max_tokens": 64, "messages": [{{"role": "user", "content": "What is the capital of France?"}}]}}"#
    ))
    .unwrap();
    let mut request = original.clone();
    list.deployment_hooks()[0]
        .pre_call_deployment_hook(&mut request, Some(CallType::AnthropicMessages))
        .await
        .unwrap();
    assert_eq!(request, original);
}

#[tokio::test]
async fn a_retrieval_call_runs_the_loop_and_answers_from_the_cache() {
    let list = installed(LISTED);
    let opened = retrieval_gate(&list).await;
    assert!(opened.gate.run);
    let plan = list.agentic_callbacks()[0]
        .build_agentic_loop_plan(&AgenticLoopCall {
            tools: &opened.gate.tools,
            model: MODEL,
            messages: &[],
            response: &opened.response,
            optional_params: &JsonMap::new(),
            logging: None,
            stream: false,
            kwargs: &opened.kwargs,
        })
        .await
        .unwrap();
    assert!(plan.run_agentic_loop);
    let messages = plan.request_patch.unwrap().messages.unwrap();
    let answer: Json =
        serde_json::from_value(serde_json::to_value(messages.last().unwrap()).unwrap()).unwrap();
    let expected: Json = serde_json::from_str(&format!(
        r#"{{"role": "user", "content": [{{"type": "tool_result", "tool_use_id": "toolu_retrieve", "content": "{GARDEN}"}}]}}"#
    ))
    .unwrap();
    assert_eq!(answer, expected);
}

#[tokio::test]
async fn an_embedding_model_stops_the_install() {
    let config = load(
        "litellm_settings:\n  callbacks: [compression_interception]\n  compression_interception_params:\n    embedding_model: text-embedding-3-small\n",
    );
    let state = state_for(&config);
    let error = state
        .sdk_callbacks
        .install(&config, &state.shared)
        .unwrap_err();
    assert!(matches!(
        error,
        ServerError::SdkCallbacks {
            source: SdkCallbackError::Compression(BuildError::EmbeddingModel { model }),
        } if model == "text-embedding-3-small"
    ));
}
