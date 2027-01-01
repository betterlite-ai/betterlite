use std::collections::BTreeMap;

use betterlite_a2a::send::error::SendCallError;
use betterlite_core::agents::json::AgentJson;
use betterlite_proxy::agent_endpoints::a2a_stream::error::{MessageError, StreamAbort};
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{JsonStream, MessageStream, StreamOpen};
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use rstest::rstest;

use super::super::bridge_stream::BridgeMessages;
use super::texts;
use crate::app::agents::a2a::state::route_state;
use crate::routes::tests::{empty_config, state_for};

fn open(litellm_params: Option<BTreeMap<String, AgentJson>>) -> StreamOpen {
    let input = r#"{"message":{"messageId":"m","role":"user","parts":[
        {"kind":"text","text":"read"},
        {"kind":"file","file":{"bytes":"YQ=="}},
        {"kind":"data","data":{"key":1},"metadata":{"version":2}}]}}"#;
    StreamOpen {
        request_id: AgentJson::from("req"),
        params: serde_json::from_str(input).unwrap(),
        api_base: None,
        litellm_params,
        agent_id: None,
        metadata: None,
        proxy_server_request: None,
        agent_extra_headers: None,
    }
}

#[rstest]
#[case::direct("openai")]
#[case::bedrock_chat("bedrock")]
#[case::langflow("langflow")]
#[tokio::test]
async fn mounted_bridge_preserves_sdk_history_parts(#[case] provider: &str) {
    let built = route_state(&state_for(&empty_config())).unwrap();
    let route = texts(&[("custom_llm_provider", provider), ("model", "agent")]);
    let mut messages = built.upstream.source.messages(open(Some(route)));
    let task = messages.next().await.unwrap().unwrap();
    let expected = r#"[
        {"kind":"text","text":"read","metadata":null},
        {"kind":"file","file":{"bytes":"YQ==","mimeType":null,"name":null},"metadata":null},
        {"kind":"data","data":{"key":1},"metadata":{"version":2}}]"#;
    let history = &task["result"]["history"][0];
    assert_eq!(history["messageId"], "m");
    assert_eq!(
        history["parts"],
        serde_json::from_str::<AgentJson>(expected).unwrap()
    );
    // Both events precede the chat request. The status has no caller history to serialize.
    let working = messages.next().await.unwrap().unwrap();
    assert_eq!(working["result"]["status"]["state"], "working");
}

struct ProviderTask(AgentJson);

impl MessageStream for ProviderTask {
    type Bridge = StreamAbort;

    fn messages(&self, _open: StreamOpen) -> JsonStream<MessageError<Self::Bridge>> {
        iter([Ok(self.0.clone())]).boxed()
    }
}

#[rstest]
#[case::native("null")]
#[case::unset("{}")]
#[case::null_provider(r#"{"custom_llm_provider":null}"#)]
#[case::empty(r#"{"custom_llm_provider":""}"#)]
#[case::pydantic(r#"{"custom_llm_provider":"pydantic_ai_agents"}"#)]
#[case::watsonx(r#"{"custom_llm_provider":"watsonx_orchestrate"}"#)]
#[case::agentcore(r#"{"custom_llm_provider":"bedrock","model":"bedrock/agentcore/runtime"}"#)]
#[tokio::test]
async fn provider_tasks_keep_their_own_wire_shape(#[case] route: &str) {
    let task: AgentJson = serde_json::from_str(r#"{"jsonrpc":"2.0","id":"req",
        "result":{"kind":"task","id":"vendor-task","history":[{"parts":[{"kind":"text","text":"read"}]}]}}"#).unwrap();
    let source = BridgeMessages(ProviderTask(task.clone()));
    let mut events = source.messages(open(serde_json::from_str(route).unwrap()));
    assert_eq!(events.next().await.unwrap().unwrap(), task);
    assert!(events.next().await.is_none());
}

#[tokio::test]
async fn malformed_completion_task_reports_the_conversion_error() {
    let source = BridgeMessages(ProviderTask(AgentJson::Null));
    let route = texts(&[("custom_llm_provider", "bedrock"), ("model", "chat")]);
    let mut events = source.messages(open(Some(route)));
    let error = events.next().await.unwrap().unwrap_err();
    let MessageError::Agent(cause) = error else {
        panic!("a malformed task must report the wire error");
    };
    assert!(matches!(
        *cause,
        SendCallError::Json {
            value: "completion bridge task",
            ..
        }
    ));
}
