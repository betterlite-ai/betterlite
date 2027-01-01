#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::error::Error as _;
use std::time::{Duration, Instant};
use std::{io, str::from_utf8, sync::Arc};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_bedrock::model_routes::{ParamMap, ParamValue};
use betterlite_config::{loader::ConfigLoader, types::Config};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::{
    ChatCall as _, ChatCallInput, ChatFailure, ChatResult, ChatStreamAnswer, TextCallMode,
};
use betterlite_http::error::{HttpError, StreamReadError};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http_fixture::{reply::reply as upstream_reply, server::serve};
use betterlite_openai::chat::deployment::vertex::{VertexChatFailure, VertexRejection};
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, deployment::Provider};
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_execution::{
    CompletionAnswer, CompletionCallAnswer, CompletionStreamAnswer,
};
use betterlite_openai::text_completion_transport::error::TextCompletionError;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_openai::{stream::SseParser, text_completion_response::CompletionResponse};
use betterlite_provider::stream_frames::reported_usage::Accumulator;
use betterlite_provider::{operation::OperationResult, vertex_dispatch::VertexAiResult};
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_tokenizer::count::runtime::runtime_counter;
use futures_util::{FutureExt as _, StreamExt as _, TryStreamExt as _, stream};
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::completion_failure;
use super::relay::{RelaySource, TextSource, answered_result, relay_bytes, relayed_stream};
use super::render::RelayModel;
use crate::routes::chat::streaming::ChatCalls;
use crate::routes::chat::{CallContext, ErrorLayer, chat_routes_with_call_id, dispatch_failure};
use crate::routes::completions::streaming::chunks::{Origin, ProviderOrigin};
use crate::routes::completions::streaming::pump::{FrameSource as _, Pump, next_frame};
use crate::routes::tests::snapshot_over;
use crate::server::{
    chat_setup::chat_executor, error::STREAM_FAILURE_MESSAGE, shared_state::shared,
};
use crate::state::ServerState;

fn config_for(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config")
}

fn executor_for(config: &Config) -> ChatExecutor {
    chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(3)).expect("executor")
}

async fn mock_call(source: &str, body: &str) -> (StatusCode, Vec<u8>) {
    let (status, _, bytes) = mock_call_at("/v1/chat/completions", source, body).await;
    (status, bytes)
}

async fn mock_call_at(path: &str, source: &str, body: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
    let config = config_for(source);
    routed_at_with_headers(path, &config, executor_for(&config), body).await
}

async fn routed_at_with_headers(
    path: &str,
    config: &Config,
    executor: ChatExecutor,
    body: &str,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request");
    let response = chat_routes_with_call_id(Arc::new(calls_over(config, executor)), false)
        .expect("router")
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let collected = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    (status, headers, collected.to_vec())
}

fn calls_over(config: &Config, executor: ChatExecutor) -> ChatCalls {
    let model_cost = Arc::clone(&executor.model_cost);
    let shared = shared(model_cost, executor.client.clone(), BTreeMap::new()).unwrap();
    let state = ServerState::new(config, Arc::new(executor), Arc::new(shared));
    ChatCalls::new(config, Arc::clone(&state.executor), &state).expect("calls")
}

#[derive(serde::Deserialize)]
struct Frame {
    choices: Vec<FrameChoice>,
}

#[derive(serde::Deserialize)]
struct FrameChoice {
    index: u32,
    delta: FrameDelta,
    finish_reason: Option<String>,
}

#[derive(serde::Deserialize)]
struct FrameDelta {
    role: Option<String>,
    content: Option<String>,
}

#[tokio::test]
async fn mock_stream_frames_use_the_injected_id_and_clock() {
    let source = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:1', api_key: k, mock_response: abcdefg, timeout: 0.1}}\n";
    let config = config_for(source);
    let mut executor = executor_for(&config);
    executor.clock = || 1_700_000_000;
    executor.next_id = || Uuid::from_u128(7);
    let (status, _, body) = routed_at_with_headers(
        "/v1/chat/completions",
        &config,
        executor,
        r#"{"model":"g","messages":[],"stream":true}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).expect("utf-8 SSE");
    let first = text
        .split("\n\n")
        .next()
        .expect("first frame")
        .trim_start_matches("data: ");
    let frame: FrameHeader = serde_json::from_str(first).expect("frame");
    assert_eq!(frame.id, format!("chatcmpl-{}", Uuid::from_u128(7)));
    assert_eq!(frame.created, 1_700_000_000);
}

#[derive(serde::Deserialize)]
struct FrameHeader {
    id: String,
    created: u64,
    model: String,
}

#[rstest]
#[case::alias("text", "text")]
#[case::router("model-router", "gpt-4o")]
#[tokio::test]
async fn a_mock_stream_answers_with_the_path_model(#[case] group: &str, #[case] expected: &str) {
    let source = format!(
        "model_list:\n  - model_name: {group}\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://127.0.0.1:1', api_key: k, mock_response: hi}}\n"
    );
    let path = format!("/openai/deployments/{group}/chat/completions");
    let request = r#"{"messages":[],"stream":true,"stream_options":{"include_usage":true}}"#;
    let (status, _, body) = mock_call_at(&path, &source, request).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).expect("utf-8 SSE");
    let mut frames = text.lines().filter_map(|line| line.strip_prefix("data: "));
    let first: FrameHeader = serde_json::from_str(frames.next().unwrap()).unwrap();
    assert_eq!(first.model, expected);
    assert_eq!(frames.next_back(), Some("[DONE]"));
    let closing: UsageFrame = serde_json::from_str(frames.next_back().unwrap()).unwrap();
    assert_eq!(closing.model, expected);
}

#[derive(serde::Deserialize)]
struct UsageFrame {
    model: String,
    choices: Vec<FrameChoice>,
    usage: UsageCounts,
}

#[derive(serde::Deserialize)]
struct UsageCounts {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

#[tokio::test]
async fn an_included_usage_chunk_closes_the_mock_stream() {
    let source = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:1', api_key: k, mock_response: abcdefg, timeout: 0.1}}\n";
    let (status, body) = mock_call(
        source,
        r#"{"model":"g","messages":[],"stream":true,"stream_options":{"include_usage":true}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).expect("utf-8 SSE");
    let frames: Vec<&str> = text
        .split("\n\n")
        .filter(|frame| !frame.is_empty())
        .collect();
    // three content chunks, the finish chunk, the usage chunk, then [DONE]
    assert_eq!(frames.len(), 6, "{text}");
    assert_eq!(frames[5], "data: [DONE]");
    let usage: UsageFrame =
        serde_json::from_str(frames[4].trim_start_matches("data: ")).expect("usage frame");
    let choice = usage.choices.first().expect("choice");
    assert_eq!(choice.index, 0);
    assert_eq!(choice.delta.role, None);
    assert_eq!(choice.delta.content, None);
    assert_eq!(choice.finish_reason, None);
    assert_eq!(usage.usage.prompt_tokens, 10);
    assert_eq!(usage.usage.completion_tokens, 20);
    assert_eq!(usage.usage.total_tokens, 30);
}

#[tokio::test]
async fn mock_stream_frames_follow_the_litellm_client_shape() {
    let source = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:1', api_key: k, mock_response: abcdefg, timeout: 0.1}}\n";
    let (status, body) = mock_call(source, r#"{"model":"g","messages":[],"stream":true}"#).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).expect("utf-8 SSE");
    let frames: Vec<&str> = text
        .split("\n\n")
        .filter(|frame| !frame.is_empty())
        .collect();
    assert_eq!(frames.len(), 5, "{text}");
    let deltas: Vec<Frame> = frames
        .iter()
        .take(3)
        .map(|frame| serde_json::from_str(frame.trim_start_matches("data: ")).expect("frame"))
        .collect();
    assert_eq!(
        deltas[0].choices[0].delta.role.as_deref(),
        Some("assistant")
    );
    assert_eq!(deltas[0].choices[0].delta.content.as_deref(), Some("abc"));
    assert_eq!(deltas[1].choices[0].delta.role, None);
    assert_eq!(deltas[1].choices[0].delta.content.as_deref(), Some("def"));
    assert_eq!(deltas[2].choices[0].delta.content.as_deref(), Some("g"));
    let finish: Frame =
        serde_json::from_str(frames[3].trim_start_matches("data: ")).expect("finish");
    assert_eq!(finish.choices[0].index, 0);
    assert_eq!(finish.choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(frames[4], "data: [DONE]");
}

#[tokio::test]
async fn an_object_mock_cannot_be_streamed() {
    let source = "model_list:\n  - model_name: g\n    litellm_params:\n      model: openai/up\n      api_base: 'http://127.0.0.1:1'\n      api_key: k\n      mock_response:\n        choices:\n          - message: {content: hi}\n";
    let (status, body) = mock_call(source, r#"{"model":"g","messages":[],"stream":true}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reply: ErrorReply = serde_json::from_slice(&body).expect("error body");
    assert_eq!(reply.error.error_type, "invalid_request_error");
    assert_eq!(reply.error.code.as_deref(), Some("400"));
}

#[derive(serde::Deserialize)]
struct ErrorReply {
    error: ErrorFields,
}

#[derive(serde::Deserialize)]
struct ErrorFields {
    #[serde(rename = "type")]
    error_type: String,
    #[serde(default)]
    message: String,
    code: Option<String>,
    litellm_call_id: Option<String>,
}

#[rstest]
#[case::streaming_error("Exception: mock_streaming_error", 529, "internal_server_error")]
#[case::content_filter(
    "Exception: content_filter_policy: blocked",
    400,
    "invalid_request_error"
)]
#[case::context_window("litellm.ContextWindowExceededError", 400, "invalid_request_error")]
#[case::internal_server("litellm.InternalServerError", 500, "internal_server_error")]
#[tokio::test]
async fn mock_calls_behavior_tests_behavior(
    #[case] sentinel: &str,
    #[case] status: u16,
    #[case] error_type: &str,
) {
    let source = format!(
        "model_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_base: 'http://127.0.0.1:1', api_key: k, mock_response: '{sentinel}', timeout: 0.1}}}}\n"
    );
    let (observed, body) = mock_call(&source, r#"{"model":"g","messages":[],"stream":true}"#).await;
    assert_eq!(observed.as_u16(), status);
    let reply: ErrorReply = serde_json::from_slice(&body).expect("error body");
    assert_eq!(reply.error.error_type, error_type);
    assert_eq!(reply.error.code, Some(status.to_string()));
}

#[rstest]
#[case::transport(Err(StreamReadError::Transport(HttpError::Timeout)))]
#[case::vertex_transport(vertexed(VertexChatFailure::Timeout))]
#[case::vertex_unsupported(vertexed(VertexChatFailure::Unsupported { operation: "chat" }))]
#[case::provider_before_content(vertexed(VertexChatFailure::Provider { status: 429, headers: Box::default(), body: QUOTA.to_vec() }))]
#[case::invalid_json(Ok(b"data: invalid\n\n".to_vec()))]
#[case::invalid_utf8(Ok(b"data: \xff\n\n".to_vec()))]
#[case::oversized(Ok(vec![b'x'; 0x0010_0001]))]
#[tokio::test]
async fn stream_error_ends_relay(#[case] input: Result<Vec<u8>, StreamReadError>) {
    let mut source = empty_relay();
    source.upstream = stream::iter(vec![input, Ok(b"data: [DONE]\n\n".to_vec())]).boxed();
    let pump = stream::unfold(Pump::new(source), next_frame::<RelaySource, io::Error>);
    let frames: Vec<_> = pump.collect().await;
    assert!(matches!(frames.as_slice(), [Err(_)]), "{frames:?}");
}

fn empty_relay() -> RelaySource {
    let config = config_for(TEXT_CALL_CONFIG);
    let executor = Arc::new(executor_for(&config));
    let client = Arc::new(executor.client.clone());
    let counter = runtime_counter(&config, &client, &executor.model_cost).unwrap();
    RelaySource {
        origin: Origin::Provider(ProviderOrigin::new("openai")),
        usage: Accumulator::default(),
        counter: Arc::new(counter),
        upstream: stream::empty().boxed(),
        parser: SseParser::default(),
        model: RelayModel::default(),
        executor,
        sent: false,
    }
}

#[tokio::test]
async fn an_ended_upstream_writes_the_done_frame() {
    let mut source = empty_relay();
    let mut pending = VecDeque::new();
    assert!(source.fill(&mut pending).await.unwrap());
    assert_eq!(pending, [Bytes::from_static(b"data: [DONE]\n\n")]);
}

#[rstest]
#[case::mismatched_operation(ChatFailure::Mismatched)]
#[case::internal(ChatFailure::Internal {
    message: String::from("the provider call could not run"),
})]
#[tokio::test]
async fn provider_framework_tests_behavior(#[case] failure: ChatFailure) {
    let layer = ErrorLayer::new(executor_for(&config_for("")).redactor).unwrap();
    let call = CallContext {
        id: "call-7",
        include_in_body: true,
        started: Instant::now(),
        errors: &layer,
    };
    let error = DispatchError::Chat { source: failure };
    let response = dispatch_failure(error, &call, None);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply: ErrorReply = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply.error.error_type, "internal_server_error");
    assert_eq!(reply.error.code.as_deref(), Some("500"));
    assert_eq!(reply.error.litellm_call_id.as_deref(), Some("call-7"));
}

async fn bridged(chunks: Vec<&str>, include_usage: bool) -> Vec<Result<Bytes, StreamReadError>> {
    let items: Vec<_> = chunks
        .into_iter()
        .map(|body| Ok(serde_json::from_str(body).unwrap()))
        .collect();
    let source = TextSource {
        stream: stream::iter(items).boxed(),
        model: String::from("client"),
        include_usage,
    };
    let pump = Pump::new(source);
    stream::unfold(pump, next_frame::<TextSource, StreamReadError>)
        .collect()
        .await
}

// A frame the text bridge wrote, read as the chat chunk the client parses
#[derive(serde::Deserialize)]
struct BridgedFrame {
    object: String,
    model: String,
    choices: Vec<FrameChoice>,
    usage: Option<BridgedUsage>,
}

#[derive(serde::Deserialize)]
struct BridgedUsage {
    total_tokens: u64,
    completion_tokens_details: Option<BridgedDetails>,
}

#[derive(serde::Deserialize)]
struct BridgedDetails {
    text_tokens: u64,
}

fn payload(frame: &Result<Bytes, StreamReadError>) -> BridgedFrame {
    let bytes = frame.as_ref().expect("frame");
    let text = from_utf8(bytes).expect("utf8");
    let body = text.strip_prefix("data: ").expect("data event").trim_end();
    serde_json::from_str(body).expect("frame json")
}

#[tokio::test]
async fn a_text_stream_becomes_chat_chunks_with_a_done_event() {
    let frames = bridged(
        vec![
            r#"{"id":"cmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"Hello"}}]}"#,
            r#"{"id":"cmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        ],
        false,
    )
    .await;
    assert_eq!(frames.len(), 3);
    let first = payload(&frames[0]);
    assert_eq!(first.object, "chat.completion.chunk");
    assert_eq!(first.model, "client");
    assert_eq!(first.choices[0].delta.content.as_deref(), Some("Hello"));
    assert_eq!(first.choices[0].delta.role.as_deref(), Some("assistant"));
    let second = payload(&frames[1]);
    assert_eq!(second.choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(second.choices[0].delta.role, None);
    assert_eq!(second.choices[0].delta.content, None);
    assert_eq!(&**frames[2].as_ref().expect("done"), b"data: [DONE]\n\n");
}

#[tokio::test]
async fn a_text_usage_chunk_needs_the_client_usage_choice() {
    let usage = r#"{"id":"cmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
    let unasked = bridged(vec![usage], false).await;
    assert_eq!(unasked.len(), 1);
    let asked = bridged(vec![usage], true).await;
    let counted = payload(&asked[0]).usage.expect("usage");
    assert_eq!(counted.total_tokens, 5);
    assert!(counted.completion_tokens_details.is_none());
    let detailed = r#"{"id":"cmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"completion_tokens_details":{"text_tokens":2}}}"#;
    let kept = bridged(vec![detailed], true).await;
    let kept_usage = payload(&kept[0]).usage.expect("usage");
    let details = kept_usage.completion_tokens_details.expect("details");
    assert_eq!(details.text_tokens, 2);
}

#[tokio::test]
async fn a_text_provider_failure_is_a_chat_provider_failure() {
    let failure = completion_failure(CompletionFailure {
        status: 429,
        error_type: Some(String::from("rate_limit_error")),
        param: None,
        message: String::from("slow down"),
    });
    let ChatFailure::Route(ChatError::Provider { response }) = failure else {
        panic!("not a provider failure");
    };
    assert_eq!(response.status, 429);
    let reply: ErrorReply = serde_json::from_slice(&response.body).expect("body");
    assert_eq!(reply.error.message, "slow down");
    assert_eq!(reply.error.error_type, "rate_limit_error");
}

#[derive(serde::Deserialize)]
struct ConvertedTextAnswer {
    object: String,
    model: String,
}

const TEXT_CALL_CONFIG: &str = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:1', api_key: k}}\n";

const TEXT_CALL_REQUEST: &[u8] =
    br#"{"model":"client","messages":[{"role":"user","content":"hi"}]}"#;

const TEXT_CALL_RESPONSE: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"upstream","choices":[{"text":"Hello","index":0,"logprobs":null,"finish_reason":"stop"}]}"#;

// The text endpoint's answer arrives in the shape the text call asked for; a crossed shape is a dispatch bug.
#[tokio::test]
async fn answered_result_takes_the_buffered_conversion_and_the_stream() {
    let config = config_for(TEXT_CALL_CONFIG);
    let executor = executor_for(&config);
    let request = ChatRequest::parse(TEXT_CALL_REQUEST).expect("chat request");
    let response: CompletionResponse =
        serde_json::from_str(TEXT_CALL_RESPONSE).expect("completion response");
    let buffered = CompletionCallAnswer::Buffered(CompletionAnswer {
        response: Box::new(response),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    });
    let ChatResult::Completion(answer) = answered_result(
        &executor,
        TextCallMode::Buffered { convert: true },
        buffered,
        &request,
    )
    .expect("buffered answer") else {
        panic!("a buffered text answer cannot fill a stream");
    };
    let body: ConvertedTextAnswer = serde_json::from_slice(&answer.body).expect("body");
    assert_eq!(body.object, "chat.completion");
    assert_eq!(body.model, "client");
    let empty_stream: CompletionStream = Box::pin(stream::empty());
    let streamed = CompletionCallAnswer::Streamed(CompletionStreamAnswer {
        stream: empty_stream,
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    });
    let ChatResult::Stream(streamed_answer) =
        answered_result(&executor, TextCallMode::Streamed, streamed, &request)
            .expect("streamed answer")
    else {
        panic!("a text stream cannot fill a buffered answer");
    };
    let frames: Vec<_> = streamed_answer.body.collect().await;
    assert_eq!(frames.len(), 1);
    assert_eq!(&**frames[0].as_ref().expect("done"), b"data: [DONE]\n\n");
}

#[tokio::test]
async fn chat_calls_follows_a_swapped_cost_map() {
    let answer = upstream_reply("200 OK", &[], TEXT_CALL_RESPONSE);
    let serving = serve(answer, Duration::ZERO).unwrap();
    let config = config_for(&TEXT_CALL_CONFIG.replace("127.0.0.1:1", &serving.address.to_string()));
    let calls = calls_over(&config, executor_for(&config));
    let mut deployment = calls.executor.deployments.first().unwrap().clone();
    let model = String::from("my-instruct");
    deployment.provider = Provider::Unsupported { model };
    assert_eq!(calls.endpoint(&deployment), ChatEndpoint::Chat);
    let text_map = r#"{"my-instruct": {"litellm_provider": "text-completion-openai"}}"#;
    calls.executor.model_cost.store(snapshot_over(text_map));
    let text = ChatEndpoint::Text { convert: true };
    assert_eq!(calls.endpoint(&deployment), text);
    let call = ChatCallInput {
        deployment,
        request: &ChatRequest::parse(TEXT_CALL_REQUEST).unwrap(),
        logging: None,
    };
    let mode = TextCallMode::Buffered { convert: true };
    Box::pin(calls.text(call, mode)).await.unwrap();
    let sent = serving.finish().unwrap();
    assert!(sent.head.starts_with("POST /completions "), "{}", sent.head);
    assert!(sent.body.contains(r#""prompt":"#), "{}", sent.body);
}

// Collect the client-facing frames for one upstream response and stream_options setting.
async fn relayed(stream_options: &str, upstream: Vec<Result<Vec<u8>, StreamReadError>>) -> String {
    let body = format!(
        "{{\"model\":\"g\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}],\"stream\":true{stream_options}}}"
    );
    let request = ChatRequest::parse(body.as_bytes()).expect("the chat request");
    let RelaySource {
        executor, counter, ..
    } = empty_relay();
    let mut deployment = executor.deployments.first().unwrap().clone();
    let model = String::from("amazon_nova/test");
    deployment.provider = Provider::Unsupported { model };
    let answer = ChatStreamAnswer {
        body: stream::iter(upstream).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let frames = relay_bytes(answer, &request, &deployment, executor, counter);
    frames
        .map(|frame| String::from_utf8(frame.unwrap().to_vec()).unwrap())
        .collect::<String>()
        .await
}

#[tokio::test]
async fn relay_bytes_keeps_the_usage_chunk_only_when_the_client_asks() {
    let usage = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{}}],\"usage\":{\"prompt_tokens\":16,\"completion_tokens\":6,\"total_tokens\":22,\"prompt_tokens_details\":{\"cached_tokens\":4}}}\n\ndata: [DONE]\n\n";
    let events = || vec![Ok(usage.as_bytes().to_vec())];
    let asked = relayed(r#","stream_options":{"include_usage":true}"#, events()).await;
    assert!(asked.contains(r#""cached_tokens":4"#), "{asked}");
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":6}"#;
    assert!(asked.contains(details), "{asked}");
    let empty = relayed(r#","stream_options":{}"#, events()).await;
    assert!(!empty.contains(r#""total_tokens":22"#), "{empty}");
}

const THROTTLED: &str = r#""type":"throttling_error","param":null,"code":"429""#;
const REASONING: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"why\"}}]}\n\n";
const RATE_LIMITED: &str = "data: {\"error\":{\"message\":\"upstream failed sk-private\",\"type\":\"rate_limit_error\",\"param\":null,\"code\":429}}\n\n";
const SANITIZED: &str = "data: {\"error\":{\"message\":\"boom sk-private\",\"type\":\"rate_limit_error\",\"trusted\":true,\"param\":\"private-param\",\"code\":429,\"provider_details\":\"private-value\"}}\n\n";
const LATER: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"later\"}}]}\n\ndata: [DONE]\n\n";
const QUOTA: &[u8] = br#"{"error":{"message":"quota exceeded sk-private","code":"429"}}"#;

fn vertexed(failure: VertexChatFailure) -> Result<Vec<u8>, StreamReadError> {
    let frames = stream::iter([Err(failure)]).boxed();
    let mut relayed = relayed_stream(OperationResult::VertexAi(VertexAiResult::Stream(frames)));
    let read = relayed.as_mut().unwrap().next();
    read.now_or_never().flatten().unwrap()
}

// a provider failure ends the relay on its one mapped frame: after content an event or a typed Vertex read keeps its status, and a first-frame event keeps its message-only class and none of its own fields
#[rstest]
#[case::event(REASONING, Ok(RATE_LIMITED.as_bytes().to_vec()), THROTTLED)]
#[case::typed_rate_limit(REASONING, vertexed(VertexChatFailure::Provider { status: 429, headers: Box::default(), body: QUOTA.to_vec() }), THROTTLED)]
#[case::typed_bad_request(REASONING, vertexed(VertexChatFailure::Provider { status: 400, headers: Box::default(), body: QUOTA.to_vec() }), r#""type":null,"param":null,"code":"400""#)]
#[case::first_event("", Ok(SANITIZED.as_bytes().to_vec()), r#""type":null,"param":null,"code":"500""#)]
#[case::rejected_credential(REASONING, vertexed(VertexChatFailure::Rejected { status: 429, kind: VertexRejection::Body, message: String::from("RESOURCE_EXHAUSTED sk-private") }), THROTTLED)]
#[case::vertex_string(REASONING, vertexed(VertexChatFailure::Provider { status: 400, headers: Box::default(), body: br#"{"error":"No healthy deployment available sk-private"}"#.to_vec() }), r#""type":null,"param":null,"code":"429""#)]
#[tokio::test]
async fn relay_bytes_ends_on_a_provider_failure(
    #[case] leading: &str,
    #[case] failure: Result<Vec<u8>, StreamReadError>,
    #[case] fields: &str,
) {
    let later = Ok(LATER.as_bytes().to_vec());
    let written = relayed("", vec![Ok(leading.as_bytes().to_vec()), failure, later]).await;
    let mut parser = SseParser::default();
    let frames = parser.push(written.as_bytes()).unwrap();
    assert!(parser.finish().is_empty(), "{written}");
    let (last, before) = frames.split_last().unwrap();
    let error = format!(r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}",{fields}}}}}"#);
    assert_eq!(last.as_slice(), error.as_bytes(), "{written}");
    assert_eq!(before.len(), usize::from(!leading.is_empty()), "{written}");
    if let [delta] = before {
        let chunk = from_utf8(delta).unwrap();
        assert!(chunk.contains(r#""reasoning_content":"why""#), "{chunk}");
    }
}

// a Vertex read keeps its typed cause, so only a real timeout reads as the read timeout
#[rstest]
#[case::timeout(VertexChatFailure::Timeout, true)]
#[case::transport(VertexChatFailure::Transport { source: TransportError::BodyTooLarge { limit: 1 } }, false)]
fn vertex_reads_keep_their_cause(#[case] failure: VertexChatFailure, #[case] timed_out: bool) {
    let read = vertexed(failure).unwrap_err();
    let kept = matches!(read, StreamReadError::Connection(_));
    let timeout = matches!(read, StreamReadError::Transport(HttpError::Timeout));
    assert_eq!((kept, timeout), (!timed_out, timed_out), "{read:?}");
}

#[tokio::test]
async fn vertex_encoding_stays_local() {
    let source = serde_json::Error::io(io::Error::other("No healthy deployment available"));
    let read = vertexed(VertexChatFailure::Encode { source }).unwrap_err();
    assert_eq!(read.status(), None);
    assert!(read.source().unwrap().is::<serde_json::Error>());
    let mut relay = empty_relay();
    relay.upstream = stream::iter([Ok(REASONING.as_bytes().to_vec()), Err(read)]).boxed();
    let mut frames = stream::unfold(Pump::new(relay), next_frame).boxed();
    frames.next().await.unwrap().unwrap();
    let error = frames.next().await.unwrap().unwrap_err();
    assert!(frames.next().await.is_none());
    assert!(!error.to_string().contains("No healthy deployment"));
}

// a null error is not an error event: a direct Nova chunk keeps its choices and the stream its [DONE]
#[tokio::test]
async fn relay_bytes_keeps_a_null_error_chunk() {
    let chunk = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"kept\"}}],\"\\u0065rror\":null}\n\ndata: [DONE]\n\n";
    let written = relayed("", vec![Ok(chunk.as_bytes().to_vec())]).await;
    assert!(written.contains(r#""content":"kept""#), "{written}");
    assert!(written.ends_with("data: [DONE]\n\n"), "{written}");
}

// the client chat text answered_result writes for one client stream_options value, over a text usage chunk
async fn answered_text(executor: &ChatExecutor, stream_options: &str) -> String {
    let body = format!(
        "{{\"model\":\"client\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}],\"stream\":true{stream_options}}}"
    );
    let request = ChatRequest::parse(body.as_bytes()).expect("the chat request");
    let usage = r#"{"id":"cmpl-1","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
    let items: Vec<Result<StreamChunk, TextCompletionError>> =
        vec![Ok(serde_json::from_str(usage).unwrap())];
    let answer = CompletionStreamAnswer {
        stream: stream::iter(items).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let ChatResult::Stream(streamed) = answered_result(
        executor,
        TextCallMode::Streamed,
        CompletionCallAnswer::Streamed(answer),
        &request,
    )
    .expect("streamed answer") else {
        panic!("a text stream cannot fill a buffered answer");
    };
    let frames: Vec<Vec<u8>> = streamed.body.try_collect().await.expect("frames");
    String::from_utf8(frames.concat()).expect("utf8")
}

// answered_result keeps a text stream's usage chunk only when the client's stream_options asked for usage
#[tokio::test]
async fn answered_result_keeps_the_usage_chunk_only_when_the_client_asks() {
    let config = config_for(TEXT_CALL_CONFIG);
    let executor = executor_for(&config);
    let asked = answered_text(&executor, r#","stream_options":{"include_usage":true}"#).await;
    assert!(asked.contains(r#""total_tokens":5"#), "{asked}");
    let empty = answered_text(&executor, r#","stream_options":{}"#).await;
    assert!(!empty.contains(r#""total_tokens":5"#), "{empty}");
}

async fn bedrock_stream(model: &str, response: Vec<u8>) -> String {
    let (status, _headers, text, _sent) = bedrock_reply(model, response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    text
}

async fn bedrock_reply(model: &str, reply: Vec<u8>) -> (StatusCode, HeaderMap, String, ParamMap) {
    bedrock_exchange(
        model,
        r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        reply,
    )
    .await
}

// the route's status, headers and text for one Bedrock streaming call, and the body the provider was sent
pub(super) async fn bedrock_exchange(
    model: &str,
    request: &str,
    response: Vec<u8>,
) -> (StatusCode, HeaderMap, String, ParamMap) {
    let serving = serve(response, Duration::ZERO).unwrap();
    let mut config = format!(
        "model_list:\n  - model_name: gateway-model\n    model_info: {{id: fixed-id}}\n    litellm_params:\n      model: {model}\n      api_key: trusted\n      api_base: 'http://{}'\n      aws_region_name: us-east-1\n",
        serving.address
    );
    let platform = model.starts_with("bedrock/claude_platform/");
    if platform {
        config.push_str("      workspace_id: fixture\n");
    }
    let (status, headers, body) = mock_call_at("/v1/chat/completions", &config, request).await;
    let upstream = serving.finish().unwrap();
    if platform {
        let head = upstream.head.to_ascii_lowercase();
        let workspace = "anthropic-workspace-id: fixture";
        assert!(head.lines().any(|line| line == workspace));
    }
    let sent = serde_json::from_str(&upstream.body).unwrap();
    (status, headers, String::from_utf8(body).unwrap(), sent)
}

#[rstest]
#[case::runtime("bedrock/chat_completions/test", concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"<reas\"}}]}\n\n",
    "data: {\"choices\":[{\"delta\":{\"content\":\"oning>why</reasoning>hello\"}}]}\n\n"
), r#""reasoning_content":"why""#)]
#[case::mantle(
    "bedrock_mantle/google.gemma-4-31b",
    "data: {\"choices\":[{\"delta\":{\"reasoning\":\"why\"}}]}\n\n",
    r#""reasoning_content":"why""#
)]
#[case::claude("bedrock/mantle/claude-sonnet-4-5", concat!(
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_stream\",\"role\":\"assistant\",\"model\":\"claude-3-haiku\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n"
), r#""content":"hello""#)]
#[tokio::test]
async fn bedrock_relay(#[case] model: &str, #[case] events: &str, #[case] expected: &str) {
    let response = upstream_reply("200 OK", &[("content-type", "text/event-stream")], events);
    let text = bedrock_stream(model, response).await;
    assert!(text.contains(expected), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

#[rstest]
#[case::throttled(400, "ThrottlingException", "429", r#""type":"throttling_error""#)]
#[case::rate_limit(429, "", "429", r#""type":"throttling_error""#)]
#[case::unavailable(500, "", "503", r#""type":null"#)]
#[case::unprocessable(422, "", "422", r#""type":null"#)]
#[tokio::test]
async fn bedrock_relay_failure(
    #[case] code: u16,
    #[case] message: &str,
    #[case] expected: &str,
    #[case] kind: &str,
) {
    let events = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"hello\"}}}}]}}\n\ndata: {{\"error\":{{\"message\":\"{message} private-value\",\"code\":{code}}}}}\n\n"
    );
    let response = upstream_reply("200 OK", &[("content-type", "text/event-stream")], &events);
    let text = bedrock_stream("bedrock/chat_completions/test", response).await;
    assert!(text.contains(r#""content":"hello""#), "{text}");
    assert!(text.contains(kind), "{text}");
    assert!(text.contains(&format!(r#""code":"{expected}""#)), "{text}");
    assert!(text.contains(r#""param":null"#));
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
}

// LiteLLM's create_response answers a first-frame error as JSON with that frame's status, not as a 200 stream.
#[tokio::test]
async fn bedrock_initial_failure_is_json() {
    let events =
        "data: {\"error\":{\"message\":\"ThrottlingException private-value\",\"code\":400}}\n\n";
    let response = upstream_reply(
        "200 OK",
        &[
            ("content-type", "text/event-stream"),
            ("x-upstream-trace", "trace-1"),
            ("set-cookie", "private-value"),
        ],
        events,
    );
    let (status, headers, text, _sent) =
        bedrock_reply("bedrock/chat_completions/test", response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert!(text.contains(r#""type":"throttling_error""#), "{text}");
    assert!(text.contains(r#""code":"429""#), "{text}");
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert_eq!(headers["x-litellm-model-id"], "fixed-id");
    assert_eq!(headers["llm_provider-x-upstream-trace"], "trace-1");
    assert!(!headers.contains_key("llm_provider-x-litellm-model-id"));
    assert_eq!(
        headers["x-litellm-model-name"],
        "bedrock/chat_completions/test"
    );
    assert_eq!(headers["x-litellm-model-group"], "gateway-model");
    assert!(
        headers["x-litellm-model-api-base"]
            .to_str()
            .unwrap()
            .starts_with("http://127.0.0.1:")
    );
    assert_eq!(headers["x-litellm-version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(headers["content-type"], "application/json");
    // a JSON error never carries the buffering headers an SSE response adds
    assert!(!headers.contains_key("cache-control"), "{headers:?}");
    assert!(!headers.contains_key("x-accel-buffering"), "{headers:?}");
    assert!(!headers.contains_key("llm_provider-set-cookie"));
}

// _map_bedrock_exception turns a runtime 500 into LiteLLM's 503 before the first-event JSON is written; a 422 keeps its status
#[rstest]
#[case::runtime_500(500, "503")]
#[case::unprocessable(422, "422")]
#[tokio::test]
async fn bedrock_initial_untyped_failure(#[case] code: u16, #[case] status: &str) {
    let sse = format!("data: {{\"error\":{{\"message\":\"private-value\",\"code\":{code}}}}}\n\n");
    let response = upstream_reply("200 OK", &[("content-type", "text/event-stream")], &sse);
    let (observed, _, text, _) = bedrock_reply("bedrock/chat_completions/test", response).await;
    assert_eq!(observed.as_str(), status, "{text}");
    assert!(text.contains(r#""type":null"#), "{text}");
    assert!(text.contains(&format!(r#""code":"{status}""#)), "{text}");
    assert!(text.contains(r#""param":null"#), "{text}");
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
}

// A first event the splitter held back sends nothing, so the failure behind it is still the first frame and the JSON answer.
#[tokio::test]
async fn bedrock_partial_reasoning_then_a_failure_is_an_error_response() {
    let events = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"<reas\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: {\"error\":{\"message\":\"private-value\",\"code\":429}}\n\n"
    );
    let response = upstream_reply("200 OK", &[("content-type", "text/event-stream")], events);
    let (status, _headers, text, _sent) =
        bedrock_reply("bedrock/chat_completions/test", response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
    assert!(text.contains(r#""type":"throttling_error""#), "{text}");
    assert!(text.contains(r#""code":"429""#), "{text}");
    assert!(!text.contains("<reas"), "{text}");
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
}

// fake_stream on the runtime surface buffers the provider's JSON answer and simulates the SSE stream from it.
#[tokio::test]
async fn bedrock_runtime_fake_stream_buffers_the_answer() {
    let answer = concat!(
        "{\"id\":\"chatcmpl-fake\",\"object\":\"chat.completion\",\"created\":1700000000,",
        "\"model\":\"openai.gpt-oss-20b\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"<reasoning>secret</reasoning>hello\"},\"finish_reason\":\"stop\"}],",
        "\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}"
    );
    let response = upstream_reply("200 OK", &[("content-type", "application/json")], answer);
    let request = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"fake_stream":true,"stream_options":{"include_usage":true}}"#;
    let (status, headers, text, sent) =
        bedrock_exchange("bedrock/chat_completions/test", request, response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(headers["content-type"], "text/event-stream; charset=utf-8");
    let events: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .collect();
    assert_eq!(events.len(), 4, "{text}");
    assert!(events[0].contains(r#""content":"hello""#));
    assert!(events[0].contains(r#""reasoning_content":"secret""#));
    assert!(!events[0].contains("finish_reason"));
    assert!(events[1].contains(r#""finish_reason":"stop""#));
    assert!(!events[1].contains("hello"));
    assert!(events[2].contains(r#""total_tokens":2"#));
    assert_eq!(events[3], "[DONE]");
    assert_eq!(text.matches(r#""usage":"#).count(), 1);
    assert!(
        events[..3]
            .iter()
            .all(|event| event.contains(r#""id":"chatcmpl-fake""#))
    );
    let expected: ParamMap = serde_json::from_str(
        r#"{"model":"test","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#,
    ).unwrap();
    assert_eq!(sent, expected);
}

#[tokio::test]
async fn invoke_relay() {
    let frame = STANDARD.decode("AAAA2wAAAEt6CQk5CzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5SjBlWEJsSWpvaVkyOXVkR1Z1ZEY5aWJHOWphMTlrWld4MFlTSXNJbWx1WkdWNElqb3dMQ0prWld4MFlTSTZleUowZVhCbElqb2lkR1Y0ZEY5a1pXeDBZU0lzSW5SbGVIUWlPaUpvWld4c2J5SjlmUT09In1kBaGf").unwrap();
    let mut response = upstream_reply(
        "200 OK",
        &[("content-type", "application/vnd.amazon.eventstream")],
        &" ".repeat(frame.len()),
    );
    response.truncate(response.len().saturating_sub(frame.len()));
    response.extend(frame);
    let text = bedrock_stream(
        "bedrock/invoke/anthropic.claude-3-sonnet-20240229-v1:0",
        response,
    )
    .await;
    assert!(text.contains(r#""content":"hello""#), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
}

#[test]
fn bedrock_explicit_id() {
    let config = config_for(
        "model_list:\n  - model_name: named\n    model_info: {id: fixed-id}\n    litellm_params: {model: bedrock/chat_completions/test, api_key: trusted}\n",
    );
    let executor = executor_for(&config);
    assert_eq!(executor.deployments.first().unwrap().model_id, "fixed-id");
}

#[tokio::test]
async fn dropped_fake_stream() {
    let request = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"fake_stream":true,"additional_drop_params":["fake_stream"]}"#;
    let response = upstream_reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        "data: {\"choices\":[{\"delta\":{\"content\":\"streamed\"}}]}\n\n",
    );
    let (status, _, text, sent) =
        bedrock_exchange("bedrock/chat_completions/test", request, response).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("streamed"));
    assert_eq!(sent.get("stream"), Some(&ParamValue::Bool(true)));
    assert!(!sent.contains_key("fake_stream"));
}

#[rstest]
#[case::mantle("bedrock_mantle/google.gemma-4-31b",r#"{"id":"chatcmpl-test","choices":[{"index":0,"message":{"role":"assistant","content":"simulated"},"finish_reason":"stop"}]}"#)]
#[case::platform("bedrock/claude_platform/claude-sonnet-4-5", r#"{"type":"message","id":"msg_a","role":"assistant","model":"claude","content":[{"type":"text","text":"simulated"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#)]
#[case::native_mantle("bedrock/mantle/claude-sonnet-4-5", r#"{"type":"message","id":"msg_a","role":"assistant","model":"claude","content":[{"type":"text","text":"simulated"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#)]
#[tokio::test]
async fn configured_simulation(#[case] model: &str, #[case] answer: &str) {
    let request = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"fake_stream":true}"#;
    let (status, _, text, sent) =
        bedrock_exchange(model, request, upstream_reply("200 OK", &[], answer)).await;
    if model.starts_with("bedrock/claude_platform/") {
        assert!(!sent.contains_key("stream"), "{sent:?}");
    }
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("simulated"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"));
}

#[tokio::test]
async fn imported_simulated_tools() {
    let request = r#"{"model":"gateway-model","messages":[{"role":"user","content":"hi"}],"stream":true,"fake_stream":true}"#;
    let answer = r#"{"id":"chatcmpl-tools","choices":[{"index":0,"message":{"role":"assistant","content":null,"reasoning_content":"thinking","tool_calls":[{"id":"call_2","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#;
    let (status, _, text, _) = bedrock_exchange(
        "bedrock/openai/test",
        request,
        upstream_reply("200 OK", &[], answer),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("chatcmpl-tools"), "{text}");
    assert!(text.contains(r#""reasoning_content":"thinking""#), "{text}");
    assert!(text.contains("call_2"));
    assert!(text.contains("lookup"));
    assert!(text.contains(r#""finish_reason":"tool_calls""#));
}

#[tokio::test]
async fn openai_stream_failure() {
    let events = concat!(
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"error\":{\"message\":\"ThrottlingException sk-private\",\"code\":400}}\n\n"
    );
    let response = upstream_reply("200 OK", &[("content-type", "text/event-stream")], events);
    let text = bedrock_stream("openai/gpt-4o", response).await;
    assert!(text.contains(r#""content":"hi""#));
    assert!(text.contains(r#""code":"400""#), "{text}");
    assert!(text.contains(r#""type":null"#));
    assert!(text.contains(STREAM_FAILURE_MESSAGE), "{text}");
    assert!(!text.contains("ThrottlingException"), "{text}");
    assert!(!text.contains("sk-private"), "{text}");
    assert!(!text.contains("[DONE]"));
}
