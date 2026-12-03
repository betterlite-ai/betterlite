#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_compaction::dispatch::ClearCall;
use betterlite_core::api::messages_native_call::MessagesConfigSelector as _;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::McpExpansion;
use betterlite_core::api::messages_native_execute::dispatch::MessagesDispatchOutcome;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_native_execute::seams::{
    InterceptorRequest, MessagesInterceptor,
};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::Object as PromptObject;
use betterlite_tokenizer::count::runtime::runtime_counter;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::runtime::Handle;

use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

use super::context::{GatewayEditorFailure, clear_call};
use super::entry_error::{GatewayEntryError, failure_outcome};
use super::optional_params::drop_host_params;
use super::service;
use super::{GatewayMessagesConfig, GatewayMessagesDispatch, GatewaySelector};

mod cache_tests;
mod chat_bridge_tests;
mod stream_cost_tests;

const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;

const STREAM: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-haiku-20240307\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

const COMPLETION: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1730000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"bridged"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;

const SUMMARY_COMPLETION: &str = r#"{"id":"chatcmpl-summary","object":"chat.completion","created":1730000001,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"<summary>condensed</summary>"},"finish_reason":"stop"}],"usage":{"prompt_tokens":123,"completion_tokens":7,"total_tokens":130}}"#;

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

fn clock() -> super::host::Clock {
    Arc::new(|| chrono::Utc::now().fixed_offset())
}

fn answering(answer: &str) -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], answer),
        Duration::ZERO,
    )
    .unwrap()
}

struct VertexMessagesRequest {
    line: String,
    head: String,
    body: String,
}

async fn vertex_messages_upstream() -> (String, tokio::task::JoinHandle<Vec<VertexMessagesRequest>>)
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..4 {
            let (stream, _peer) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut raw_head = Vec::new();
            loop {
                let mut line = Vec::new();
                reader.read_until(b'\n', &mut line).await.unwrap();
                let ended = line == b"\r\n";
                raw_head.extend_from_slice(&line);
                if ended {
                    break;
                }
            }
            let head = String::from_utf8(raw_head).unwrap();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or_default();
            let mut request_body = vec![0_u8; length];
            reader.read_exact(&mut request_body).await.unwrap();
            let request_body = String::from_utf8(request_body).unwrap();
            let line = head.lines().next().unwrap_or_default().to_owned();
            let (status, content_type, body) = if line.contains("/token ") {
                (
                    "200 OK",
                    "application/json",
                    r#"{"access_token":"vertex-access-token","expires_in":3600,"token_type":"Bearer"}"#,
                )
            } else if line.contains("streamRawPredict") {
                ("200 OK", "text/event-stream", STREAM)
            } else {
                ("200 OK", "application/json", MESSAGE)
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            requests.push(VertexMessagesRequest {
                line,
                head,
                body: request_body,
            });
        }
        requests
    });
    (format!("http://{address}"), server)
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

#[test]
fn a_classified_native_failure_retains_all_exception_fields() {
    let failure = NativeMessagesFailure {
        class: String::from("BadRequestError"),
        message: String::from("prompt is too long"),
        status: Some(422_u16),
        kind: Some(String::from("invalid_request_error")),
        param: Some(String::from("messages")),
        code: Some(String::from("too_long")),
    };
    let outcome = failure_outcome(GatewayEntryError::Native(Box::new(failure))).unwrap();
    let MessagesDispatchOutcome::Raised(raised) = outcome else {
        panic!("the native failure was reclassified");
    };
    assert_eq!(raised.class, "BadRequestError");
    assert_eq!(raised.message, "prompt is too long");
    assert_eq!(raised.status, Some(422_u16));
    assert_eq!(raised.kind.as_deref(), Some("invalid_request_error"));
    assert_eq!(raised.param.as_deref(), Some("messages"));
    assert_eq!(raised.code.as_deref(), Some("too_long"));
}

#[test]
fn a_plain_native_exception_stays_on_the_base_llm_path() {
    let failure = NativeMessagesFailure {
        class: String::from("Exception"),
        message: String::from("prompt is too long"),
        status: None,
        kind: None,
        param: None,
        code: None,
    };
    let outcome = failure_outcome(GatewayEntryError::Native(Box::new(failure))).unwrap();
    let MessagesDispatchOutcome::BaseLlmException(exception) = outcome else {
        panic!("the plain native exception was not classified on resume");
    };
    assert_eq!(exception.status_code, 500_u16);
    assert_eq!(exception.message, "prompt is too long");
}

#[tokio::test]
async fn the_clear_editor_rejects_an_invalid_spec() {
    let config = load("");
    let state = state_for(&config);
    let client = Arc::new(state.executor.client.clone());
    let counter = runtime_counter(&config, &client, &BundledCatalog::default().get()).unwrap();
    let result = clear_call(
        Arc::new(counter),
        Handle::current(),
        ClearCall {
            model: String::from("gpt-4o-mini"),
            messages: Vec::new(),
            tools: None,
            system: None,
            edit_spec: Json::Text(String::from("invalid")),
        },
    );
    assert!(matches!(result, Err(GatewayEditorFailure::Spec(_))));
}

fn entry_of(error: MessagesCallError) -> String {
    match error {
        MessagesCallError::Call(failure) => {
            assert_eq!(failure.status, Some(500));
            failure.message
        }
        other @ (MessagesCallError::Steps(_)
        | MessagesCallError::Context(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig) => panic!("the call answered {other}"),
    }
}

fn failure_of(result: Result<MessagesOutcome, MessagesCallError>) -> CallFailure {
    match error_of(result) {
        MessagesCallError::Call(failure) => *failure,
        other @ (MessagesCallError::Steps(_)
        | MessagesCallError::Context(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig) => panic!("the call answered {other}"),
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

fn minimax_config(api_base: &str) -> Config {
    load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: minimax/MiniMax-M2\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

fn chat_config(api_base: &str) -> Config {
    load(&format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {api_base}\n      api_key: sk-upstream\n"
    ))
}

fn two_chat_config(first: &str, second: &str) -> Config {
    load(&format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {first}\n      api_key: first-key\n    model_info:\n      id: first-deployment\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {second}\n      api_key: second-key\n    model_info:\n      id: second-deployment\n"
    ))
}

#[tokio::test]
async fn the_route_builds_the_gateway_dispatch_and_optional_routing() {
    let empty_state = state_for(&load(""));
    let (dispatch, routing) = super::super::dispatch_and_routing(&empty_state);
    assert!(routing.is_none());
    let data = anthropic_request(
        "http://127.0.0.1:1",
        r#", "mock_response":"route dispatch""#,
    );
    assert_eq!(
        text_of(&answer_of(dispatch.dispatch(data).await.unwrap())),
        Some("route dispatch")
    );

    let configured_state = state_for(&anthropic_config("http://127.0.0.1:1"));
    let (_, configured_routing) = super::super::dispatch_and_routing(&configured_state);
    assert!(configured_routing.is_some());
}

fn summary_config(api_base: &str, summary_api_base: &str) -> Config {
    load(&format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\ngeneral_settings:\n  context_management_summary_model: summary-deployment\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {api_base}\n      api_key: sk-upstream\n  - model_name: summary-deployment\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {summary_api_base}\n      api_key: sk-upstream\n"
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
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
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
async fn the_native_request_projects_optional_parameters_to_the_provider() {
    let upstream = answering(MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let mut config = anthropic_config(&api_base);
    config.litellm_settings.default_max_tokens = 99;
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let mut data = anthropic_request(
        &api_base,
        r#", "temperature":0.25,"top_p":0.8,"top_k":7,"stop_sequences":["stop"]"#,
    );
    data.remove("max_tokens");
    dispatch.dispatch(data).await.unwrap();
    let request = upstream.finish().unwrap();
    assert!(request.body.contains("\"max_tokens\":99"));
    assert!(request.body.contains("\"temperature\":0.25"));
    assert!(request.body.contains("\"top_p\":0.8"));
    assert!(request.body.contains("\"top_k\":7"));
    assert!(request.body.contains("\"stop_sequences\":[\"stop\"]"));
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
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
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
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = anthropic_request(&format!("http://{}", upstream.address), "");
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(500_u16));
    assert_eq!(failure.error_type.as_deref(), Some("InternalServerError"));
    let _request = upstream.finish().unwrap();
}

#[tokio::test]
async fn a_minimax_deployment_goes_through_the_host_steps() {
    let upstream = answering(MESSAGE);
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&minimax_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"minimax/MiniMax-M2","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream"}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(
        body.get("type").and_then(|value| value.as_str()),
        Some("message")
    );
    assert_eq!(text_of(&body), Some("hello"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/v1/messages"));
    assert!(request.body.contains("hello"));
}

#[tokio::test]
async fn a_raw_host_failure_is_classified_by_the_continuation() {
    let upstream = serve(
        reply(
            "400 Bad Request",
            &[("content-type", "text/plain")],
            "prompt is too long",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&minimax_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"minimax/MiniMax-M2","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"sk-upstream"}}"#
    ));
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.error_type.as_deref(), Some("BadRequestError"));
    assert!(failure.message.contains("prompt is too long"));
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
fn the_selector_routes_vertex_claude_to_the_native_adapter() {
    let selector = GatewaySelector::new();
    let vertex = selector.select("vertex_ai", "claude-3-5-sonnet@20240620");
    assert!(matches!(vertex, Some(GatewayMessagesConfig::VertexAi)));
    let bedrock = selector.select("bedrock", "anthropic.claude-3-haiku-20240307-v1:0");
    assert!(matches!(
        bedrock,
        Some(GatewayMessagesConfig::Unbuilt("anthropic_messages_bedrock"))
    ));
}

#[test]
fn the_selector_keeps_unbuilt_claude_providers_model_gated() {
    assert!(
        GatewaySelector::new()
            .select("azure_ai", "gpt-4o")
            .is_none()
    );
}

#[rstest::rstest]
#[case::meta("meta", "anthropic_messages_meta")]
#[case::prism("prism", "anthropic_messages_prism")]
#[case::cortecs("cortecs", "anthropic_messages_cortecs")]
#[case::sail("sail", "anthropic_messages_sail")]
fn the_selector_names_each_registered_json_messages_provider(
    #[case] provider: &str,
    #[case] entry: &str,
) {
    let selector = GatewaySelector::new();
    assert!(matches!(
        selector.select(provider, "claude-3-haiku"),
        Some(GatewayMessagesConfig::Unbuilt(actual)) if actual == entry
    ));
}

#[tokio::test]
async fn a_vertex_claude_request_reaches_vertex_credential_validation() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(
        r#"{"model":"vertex_ai/claude-3-5-sonnet@20240620","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream"}"#,
    );
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(500_u16));
    assert_eq!(failure.error_type.as_deref(), Some("VertexAIError"));
    assert!(!failure.message.contains("anthropic_messages_vertex_ai"));
}

#[tokio::test]
async fn a_vertex_claude_transform_error_keeps_its_bad_request_status() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let failure = failure_of(
        dispatch
            .dispatch(object(
                r#"{"model":"vertex_ai/claude-sonnet-4-6","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"reasoning_effort":"extreme"}"#,
            ))
            .await,
    );
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.error_type.as_deref(), Some("BadRequestError"));
}

#[tokio::test]
async fn a_vertex_claude_deployment_uses_its_pinned_credentials_and_endpoint() {
    let (api_base, upstream) = vertex_messages_upstream().await;
    let config = load(&format!(
        "model_list:\n  - model_name: vertex-messages\n    litellm_params:\n      model: vertex_ai/claude-sonnet-4-6\n      api_base: {api_base}\n      vertex_project: vertex-project\n      vertex_location: us-central1\n      vertex_credentials:\n        type: authorized_user\n        client_id: client-id\n        client_secret: client-secret\n        refresh_token: refresh-token\n        token_uri: {api_base}/token\n"
    ));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let body = answer_of(
        dispatch
            .dispatch(object(
                r#"{"model":"vertex-messages","max_tokens":16,"messages":[{"role":"user","content":"hello"}]}"#,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(text_of(&body), Some("hello"));
    let MessagesOutcome::Stream { mut source, .. } = dispatch
        .dispatch(object(
            r#"{"model":"vertex-messages","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"stream":true}"#,
        ))
        .await
        .unwrap()
    else {
        panic!("the Vertex Messages stream answered as a message");
    };
    let mut frames = Vec::new();
    while let Some(item) = source.items.next().await {
        match item.unwrap() {
            StreamItem::Bytes(bytes) => frames.extend_from_slice(&bytes),
            StreamItem::Chunk(_) | StreamItem::Text(_) => {
                panic!("the Vertex Messages stream yielded a shaped item")
            }
        }
    }
    let stream = String::from_utf8(frames).unwrap();
    assert!(stream.contains("message_start"));
    let requests = upstream.await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].line.contains("/token"));
    let partner = &requests[1];
    assert!(partner.line.contains(
        "/v1/projects/vertex-project/locations/us-central1/publishers/anthropic/models/claude-sonnet-4-6:rawPredict"
    ));
    assert!(
        partner
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer vertex-access-token")
    );
    assert!(
        partner
            .body
            .contains("\"anthropic_version\":\"vertex-2023-10-16\"")
    );
    assert!(!partner.body.contains("\"model\""));
    let streamed = &requests[3];
    assert!(streamed.line.contains("streamRawPredict?alt=sse"));
}

#[tokio::test]
async fn a_bedrock_claude_deployment_answers_the_not_built_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(
        r#"{"model":"bedrock/anthropic.claude-3-haiku-20240307-v1:0","max_tokens":16,"messages":[{"role":"user","content":"hello"}],"api_key":"sk-upstream"}"#,
    );
    let message = entry_of(error_of(dispatch.dispatch(data).await));
    assert!(message.contains("anthropic_messages_bedrock"));
}

#[tokio::test]
async fn an_openai_deployment_without_the_setting_answers_the_responses_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request("");
    let message = entry_of(error_of(dispatch.dispatch(data).await));
    assert!(message.contains("anthropic_messages_responses"));
}

#[tokio::test]
async fn the_mcp_outcome_answers_the_not_built_failure() {
    let state = state_for(&load(""));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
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
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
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
    let interceptor: Arc<dyn MessagesInterceptor> = Arc::new(AnsweringInterceptor);
    let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(vec![interceptor]);
    let dispatch = GatewayMessagesDispatch::new(&state, interceptors, clock());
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
    let config = load(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: config-key\n",
    );
    let state = state_for(&config);
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#","api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
    assert!(
        request
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-upstream")
    );
    assert!(!request.body.contains("api_base"));
    assert!(!request.body.contains("sk-upstream"));
}

#[tokio::test]
async fn the_chat_bridge_falls_back_to_the_litellm_model_without_metadata() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(r#", "api_base":"{api_base}""#));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
}

#[tokio::test]
async fn the_chat_bridge_consumes_model_info_without_forwarding_it() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#", "api_base":"{api_base}","model_info":{{"id":"{model_id}"}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(!request.body.contains("model_info"));
}

#[tokio::test]
async fn routed_deployment_id_wins_over_conflicting_top_level_model_info() {
    let first = answering(&COMPLETION.replace("bridged", "top-level deployment"));
    let second = answering(&COMPLETION.replace("bridged", "routed deployment"));
    let first_base = format!("http://{}/v1", first.address);
    let second_base = format!("http://{}/v1", second.address);
    let state = state_for(&two_chat_config(&first_base, &second_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let body = answer_of(
        dispatch
            .dispatch(openai_request(
                r#", "model_info":{"id":"first-deployment"},"litellm_metadata":{"model_info":{"id":"second-deployment"}}"#,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(text_of(&body), Some("routed deployment"));
    let request = second.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
    assert!(first.finish().is_err());
}

#[tokio::test]
async fn empty_top_level_model_info_does_not_hide_routed_deployment_id() {
    let first = answering(&COMPLETION.replace("bridged", "fallback deployment"));
    let second = answering(&COMPLETION.replace("bridged", "routed deployment"));
    let first_base = format!("http://{}/v1", first.address);
    let second_base = format!("http://{}/v1", second.address);
    let state = state_for(&two_chat_config(&first_base, &second_base));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let body = answer_of(
        dispatch
            .dispatch(openai_request(
                r#", "model_info":{},"litellm_metadata":{"model_info":{"id":"second-deployment"}}"#,
            ))
            .await
            .unwrap(),
    );
    assert_eq!(text_of(&body), Some("routed deployment"));
    second.finish().unwrap();
    assert!(first.finish().is_err());
}

#[tokio::test]
async fn unsupported_model_info_controls_are_rejected_by_name() {
    let state = state_for(&chat_config("http://127.0.0.1:1"));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let failure = failure_of(
        dispatch
            .dispatch(openai_request(
                r#", "model_info":{"base_model":"openai/gpt-4o"}"#,
            ))
            .await,
    );
    assert_eq!(failure.status, Some(400_u16));
    assert!(failure.message.contains("model_info.base_model"));
}

#[tokio::test]
async fn the_chat_bridge_rejects_non_object_model_info() {
    let state = state_for(&chat_config("http://127.0.0.1:1"));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let failure = failure_of(
        dispatch
            .dispatch(openai_request(r#", "model_info":"invalid""#))
            .await,
    );
    assert_eq!(failure.status, Some(400_u16));
    assert!(failure.message.contains("model_info"));
}

#[tokio::test]
async fn the_chat_bridge_streams_translated_completion_chunks() {
    let chunks = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"bridged\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], chunks),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#", "stream":true,"api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}}"#
    ));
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
    let body = String::from_utf8(frames).unwrap();
    assert!(body.contains("message_start"));
    assert!(body.contains("message_delta"));
    assert!(body.contains("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.line.contains("/chat/completions"));
}

#[tokio::test]
async fn a_compact_edit_without_a_summary_model_answers_the_configuration_error() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#","api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}},"context_management":{{"edits":[{{"type":"compact_20260112"}}]}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    let edit = body
        .get("context_management")
        .and_then(|value| value.get("applied_edits"))
        .and_then(|value| value.get(0))
        .expect("the compact edit is reported");
    assert_eq!(
        edit.get("error").and_then(|value| value.as_str()),
        Some("summary_model_not_configured")
    );
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(!request.body.contains("context_management"));
}

#[tokio::test]
async fn a_compact_edit_summarizes_the_history_with_the_configured_summary_model() {
    let main = answering(COMPLETION);
    let summary = answering(SUMMARY_COMPLETION);
    let api_base = format!("http://{}/v1", main.address);
    let summary_base = format!("http://{}/v1", summary.address);
    let state = state_for(&summary_config(&api_base, &summary_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let question = "hello world ".repeat(60_000);
    let data = object(&format!(
        r#"{{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{{"role":"user","content":"{question}"}}],"api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}},"context_management":{{"edits":[{{"type":"compact_20260112","trigger":{{"type":"input_tokens","value":50000}}}}]}}}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    let block = body
        .get("content")
        .and_then(|content| content.get(0))
        .expect("the compaction block leads the answer");
    let kind = block.get("type").and_then(|value| value.as_str());
    assert_eq!(kind, Some("compaction"));
    let text = block.get("content").and_then(|value| value.as_str());
    assert_eq!(text, Some("condensed"));
    let edit = body
        .get("context_management")
        .and_then(|value| value.get("applied_edits"))
        .and_then(|value| value.get(0))
        .expect("the compact edit is reported");
    let serialized_edit = serde_json::to_string(edit).unwrap();
    assert!(serialized_edit.contains("\"summary_input_tokens\":123"));
    let main_request = main.finish().unwrap();
    assert!(main_request.body.contains("condensed"));
    let summary_request = summary.finish().unwrap();
    assert!(summary_request.line.contains("/chat/completions"));
    assert!(summary_request.body.contains("hello world hello world"));
}

#[tokio::test]
async fn a_compaction_trigger_error_is_the_context_management_failure() {
    let state = state_for(&chat_config("http://127.0.0.1:1"));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(
        r#","context_management":{"edits":[{"type":"compact_20260112","trigger":{"type":"input_tokens","value":10}}]}"#,
    );
    match error_of(dispatch.dispatch(data).await) {
        MessagesCallError::Context(context) => {
            assert_eq!(context.status, 400_u16);
            assert!(context.message.contains("at least 50000 tokens"));
        }
        other @ (MessagesCallError::Steps(_)
        | MessagesCallError::Call(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig) => panic!("the call answered {other}"),
    }
}

#[tokio::test]
async fn the_output_format_becomes_the_provider_response_format() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#","api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}},"output_format":{{"type":"json_schema","schema":{{"type":"object","properties":{{"name":{{"type":"string"}}}}}}}}"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let request = upstream.finish().unwrap();
    assert!(request.body.contains("\"response_format\""));
    assert!(request.body.contains("\"additionalProperties\":false"));
    assert!(!request.body.contains("\"output_format\""));
}

#[tokio::test]
async fn a_chat_control_the_bridge_cannot_apply_is_refused_by_name() {
    let state = state_for(&chat_config("http://127.0.0.1:1"));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(r#","extra_headers":{"x-test":"1"}"#);
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
    assert!(failure.message.contains("extra_headers"));
}

#[tokio::test]
async fn the_callers_timeout_reaches_the_chat_deployment() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            COMPLETION,
        ),
        Duration::from_millis(200),
    )
    .unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#","api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}},"timeout":0.05"#
    ));
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(408_u16));
    assert!(
        failure
            .message
            .contains("did not answer within the deployment timeout")
    );
    let _request = upstream.finish().unwrap();
}

#[tokio::test]
async fn a_null_chat_timeout_keeps_the_deployment_timeout() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let model_id = state.executor.deployments[0].model_id.clone();
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = openai_request(&format!(
        r#", "api_base":"{api_base}","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}},"timeout":null"#
    ));
    let body = answer_of(dispatch.dispatch(data).await.unwrap());
    assert_eq!(text_of(&body), Some("bridged"));
    let _request = upstream.finish().unwrap();
}

#[tokio::test]
async fn a_timed_out_base_exception_becomes_a_timeout_answer() {
    let body = r#"{"type":"error","error":{"type":"api_error","message":"Request timed out"}}"#;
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
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = anthropic_request(&format!("http://{}", upstream.address), "");
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(408_u16));
    assert!(failure.message.contains("Request timed out"));
    let _request = upstream.finish().unwrap();
}

#[tokio::test]
async fn a_raw_minimax_host_timeout_is_classified_as_a_timeout_answer() {
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"Request timed out"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = minimax_config(&format!("http://{}", upstream.address));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"minimax/MiniMax-M2","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"http://{}","api_key":"sk-upstream"}}"#,
        upstream.address
    ));
    let failure = failure_of(dispatch.dispatch(data).await);
    assert_eq!(failure.status, Some(408_u16));
    assert!(failure.message.contains("Request timed out"));
    upstream.finish().unwrap();
}

#[test]
fn additional_drop_params_removes_top_level_and_nested_host_params() {
    let params: PromptObject =
        serde_json::from_str(r#"{"temperature":1.0,"top_p":0.9,"extra":{"inner":"x","keep":"y"}}"#)
            .unwrap();
    let kwargs: IndexMap<String, Json> =
        serde_json::from_str(r#"{"additional_drop_params":["top_p","extra.inner"]}"#).unwrap();
    let dropped = drop_host_params(params, &kwargs).unwrap();
    let expected: PromptObject =
        serde_json::from_str(r#"{"temperature":1.0,"extra":{"keep":"y"}}"#).unwrap();
    assert_eq!(dropped, expected);
    let invalid: IndexMap<String, Json> =
        serde_json::from_str(r#"{"additional_drop_params":"top_p"}"#).unwrap();
    let refused = drop_host_params(PromptObject::new(), &invalid).unwrap_err();
    assert_eq!(refused.status, Some(400_u16));
    assert_eq!(refused.param.as_deref(), Some("additional_drop_params"));
}

#[tokio::test]
async fn the_gateway_reads_the_shared_environment_and_its_clock() {
    let config = load("");
    let environment = BTreeMap::from([
        ("EDENAI_API_KEY".to_owned(), "eden-key".to_owned()),
        (
            "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING".to_owned(),
            "TRUE".to_owned(),
        ),
    ]);
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            environment.clone(),
        )
        .unwrap(),
    );
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    let pinned = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00").unwrap();
    let at = pinned;
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), Arc::new(move || at));
    assert_eq!(dispatch.parts.cache.environment, environment);
    let host = dispatch
        .parts
        .host
        .as_ref()
        .expect("the host builds from an empty config");
    assert_eq!(host.anthropic.environment, environment);
    assert!(host.eden.api_key.is_some());
    assert_eq!((host.clock)(), pinned);
}

#[test]
fn the_gateway_host_knows_configured_model_group_names() {
    let config = load(
        "model_list:\n  - model_name: vertex-messages\n    litellm_params:\n      model: vertex_ai/claude-sonnet-4-6\n      api_base: http://127.0.0.1:8080\n      vertex_project: vertex-project\n      vertex_location: us-central1\n      vertex_credentials: {type: authorized_user, client_id: client-id, client_secret: client-secret, refresh_token: refresh-token, token_uri: http://127.0.0.1:8080/token}\n",
    );
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let host = dispatch
        .parts
        .host
        .as_ref()
        .expect("the Vertex Messages host builds");
    assert!(host.anthropic.known_model_names.contains("vertex-messages"));
    assert_eq!(
        host.vertex_models
            .get("vertex-messages")
            .map(String::as_str),
        Some("claude-sonnet-4-6")
    );
    let pinned = host.vertex_pinned.get("vertex-messages").unwrap();
    assert_eq!(pinned.api_base.as_deref(), Some("http://127.0.0.1:8080"));
    assert_eq!(pinned.credentials.len(), 1);
    assert_eq!(
        pinned.options.get("vertex_project"),
        Some(&Json::Text("vertex-project".to_owned()))
    );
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
