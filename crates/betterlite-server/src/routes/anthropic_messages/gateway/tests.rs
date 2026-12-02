#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::api::messages_native_call::seams::McpExpansion;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    InterceptorRequest, MessagesInterceptor,
};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;

use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::tests::state_for;
use crate::stream_chunks::StreamItem;

use super::service;
use super::{GatewayMessagesConfig, GatewayMessagesDispatch, GatewaySelector};

const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

const STREAM: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-haiku-20240307\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

const COMPLETION: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1730000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"bridged"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;

fn load(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

fn object(value: &str) -> JsonMap {
    serde_json::from_str(value).unwrap()
}

fn no_interceptors() -> Arc<[Arc<dyn MessagesInterceptor>]> {
    Arc::from(Vec::new())
}

fn anthropic_request(api_base: &str, extra: &str) -> JsonMap {
    object(&format!(
        r#"{{"model":"anthropic/claude-3-haiku-20240307","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream"{extra}}}"#
    ))
}

fn openai_request(extra: &str) -> JsonMap {
    object(&format!(
        r#"{{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}]{extra}}}"#
    ))
}

fn answer_of(outcome: MessagesOutcome) -> JsonMap {
    match outcome {
        MessagesOutcome::Message { body, .. } => body,
        MessagesOutcome::Stream { .. } => panic!("the call answered a stream"),
    }
}

fn error_of(result: Result<MessagesOutcome, MessagesCallError>) -> MessagesCallError {
    match result {
        Ok(_) => panic!("the call answered"),
        Err(error) => error,
    }
}

fn entry_of(error: MessagesCallError) -> String {
    match error {
        MessagesCallError::Call(failure) => {
            assert_eq!(failure.status, Some(500));
            failure.message
        }
        other => panic!("the call answered {other}"),
    }
}

fn text_of(body: &JsonMap) -> Option<&str> {
    body.get("content")
        .and_then(|content| content.get(0))
        .and_then(|block| block.get("text"))
        .and_then(|text| text.as_str())
}

fn anthropic_config(api_base: &str) -> Config {
    load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

fn chat_config(api_base: &str) -> Config {
    load(&format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

#[tokio::test]
async fn the_anthropic_arm_answers_the_upstream_message() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], MESSAGE),
        Duration::ZERO,
    )
    .unwrap();
    let config = anthropic_config(&format!("http://{}", upstream.address));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = anthropic_request(&format!("http://{}", upstream.address), "");
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(
        body.get("type").and_then(|value| value.as_str()),
        Some("message")
    );
    assert_eq!(text_of(&body), Some("hello"));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
}

#[tokio::test]
async fn the_anthropic_arm_relays_the_upstream_stream() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], STREAM),
        Duration::ZERO,
    )
    .unwrap();
    let config = anthropic_config(&format!("http://{}", upstream.address));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = anthropic_request(&format!("http://{}", upstream.address), r#","stream":true"#);
    let MessagesOutcome::Stream { mut source, .. } = dispatch.dispatch(data).await.unwrap() else {
        panic!("the call answered a message");
    };
    let mut frames = Vec::new();
    while let Some(item) = source.items.next().await {
        match item.unwrap() {
            StreamItem::Bytes(bytes) => frames.extend_from_slice(&bytes),
            StreamItem::Chunk(_) | StreamItem::Text(_) => {
                panic!("the stream yielded a shaped item")
            }
        }
    }
    let text = String::from_utf8(frames).unwrap();
    assert!(text.contains("message_start"));
    assert!(text.contains("message_stop"));
    let _request = upstream.finish().unwrap();
}

#[tokio::test]
async fn an_upstream_failure_becomes_the_calls_own_failure() {
    let body = r#"{"type":"error","error":{"type":"api_error","message":"upstream exploded"}}"#;
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = anthropic_config(&format!("http://{}", upstream.address));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = anthropic_request(&format!("http://{}", upstream.address), "");
    let message = entry_of(error_of(dispatch.dispatch(data).await));
    assert!(message.contains("upstream exploded"));
    let _request = upstream.finish().unwrap();
}

#[test]
fn the_anthropic_selector_matches_every_anthropic_model() {
    let selector = GatewaySelector::new();
    let config = selector.select("anthropic", "claude-3-haiku-20240307");
    assert!(matches!(config, Some(GatewayMessagesConfig::Anthropic)));
}

#[test]
fn the_selector_answers_none_for_bedrock_converse_and_vertex_gemini() {
    assert!(
        GatewaySelector::new()
            .select(
                "bedrock",
                "converse/anthropic.claude-3-5-sonnet-20240620-v1:0"
            )
            .is_none()
    );
    assert!(
        GatewaySelector::new()
            .select("vertex_ai", "gemini-2.0-flash")
            .is_none()
    );
}

#[test]
fn the_selector_answers_unbuilt_for_claude_only_native_arms() {
    let selector = GatewaySelector::new();
    let vertex = selector.select("vertex_ai", "claude-3-5-sonnet@20240620");
    assert!(matches!(
        vertex,
        Some(GatewayMessagesConfig::Unbuilt(
            "anthropic_messages_vertex_ai"
        ))
    ));
    let bedrock = selector.select("bedrock", "anthropic.claude-3-haiku-20240307-v1:0");
    assert!(matches!(
        bedrock,
        Some(GatewayMessagesConfig::Unbuilt("anthropic_messages_bedrock"))
    ));
}

#[tokio::test]
async fn a_vertex_claude_deployment_answers_the_not_built_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = object(
        r#"{"model":"vertex_ai/claude-3-5-sonnet@20240620","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream"}"#,
    );
    let message = entry_of(error_of(dispatch.dispatch(data).await));
    assert!(message.contains("anthropic_messages_vertex_ai"));
}

#[tokio::test]
async fn a_bedrock_claude_deployment_answers_the_not_built_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = object(
        r#"{"model":"bedrock/anthropic.claude-3-haiku-20240307-v1:0","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream"}"#,
    );
    let message = entry_of(error_of(dispatch.dispatch(data).await));
    assert!(message.contains("anthropic_messages_bedrock"));
}

#[tokio::test]
async fn an_openai_deployment_without_the_setting_answers_the_responses_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = openai_request("");
    let message = entry_of(error_of(dispatch.dispatch(data).await));
    assert!(message.contains("anthropic_messages_responses"));
}

#[tokio::test]
async fn the_mcp_outcome_answers_the_not_built_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let tools = r#","tools":[{"name":"get_weather","description":"weather","input_schema":{"type":"object"}}]"#;
    let data = object(&format!(
        r#"{{"model":"anthropic/claude-3-haiku-20240307","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_key":"sk-upstream"{tools}}}"#
    ));
    let message = entry_of(error_of(
        service::dispatch_with(&dispatch.parts, &[], &ExpandingMcp, data).await,
    ));
    assert!(message.contains("anthropic_messages_mcp"));
}

#[tokio::test]
async fn a_mock_response_answers_without_a_provider() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = anthropic_request(
        "http://127.0.0.1:1",
        r#","mock_response":"hello from mock""#,
    );
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("hello from mock"));
}

#[tokio::test]
async fn the_interceptor_answers_before_the_provider() {
    let state = state_for(&load(""));
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> =
        Arc::from(vec![
            Arc::new(AnsweringInterceptor) as Arc<dyn MessagesInterceptor>
        ]);
    let dispatch = GatewayMessagesDispatch::new(&state, interceptors);
    let data = anthropic_request("http://127.0.0.1:1", "");
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(
        body.get("id").and_then(|value| value.as_str()),
        Some("msg_interceptor")
    );
}

#[tokio::test]
async fn an_openai_deployment_with_the_setting_bridges_to_chat_completions() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            COMPLETION,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors());
    let data = openai_request(&format!(
        r#","api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
}

struct ExpandingMcp;

impl McpExpansion for ExpandingMcp {
    fn expands(&self, _tools: &[Json]) -> bool {
        true
    }
}

struct AnsweringInterceptor;

#[async_trait]
impl MessagesInterceptor for AnsweringInterceptor {
    fn can_handle(&self, _tools: Option<&[Json]>, _provider: Option<&str>) -> bool {
        true
    }

    async fn handle(
        &self,
        _request: &InterceptorRequest<'_>,
    ) -> Result<MessagesEntryResult, MessagesExecuteError> {
        let body: Json = serde_json::from_str(
            r#"{"id":"msg_interceptor","type":"message","role":"assistant","content":[{"type":"text","text":"from interceptor"}]}"#,
        )
        .unwrap();
        Ok(MessagesEntryResult::Response(body))
    }
}
