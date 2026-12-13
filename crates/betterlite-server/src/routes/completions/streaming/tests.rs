#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_core::operation::text_stream::TextStreamResult;
use betterlite_error::envelope::WireField;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::text_completion_stream::{DONE_FRAME, without_nulls};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::bedrock_dispatch::{BedrockChatResult, Frames};
use betterlite_provider::operation::OperationResult;
use betterlite_server_management::python_hooks::PythonHooks;
use futures_util::{StreamExt as _, stream};
use http::HeaderMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::chunks::{ChatChunks, chat_stream_answer, frames_answer};
use super::{StreamRoute, StreamUsage, provider_stream, render};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::error::stream_error_envelope;

fn deployment() -> ChatDeployment {
    let listed = ModelDeployment {
        model_name: String::from("text-model"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(String::from("openai/gpt-3.5-turbo-instruct")),
            api_base: Some(String::from("http://127.0.0.1:9/v1")),
            api_key: Some(SecretString::from("configured-key")),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    ChatDeployment::resolve(&listed, &OpenAiDefaults::default()).expect("deployment")
}

fn chunk(text: &str) -> Json {
    serde_json::from_str(text).expect("chunk")
}

fn result(items: Vec<Result<Json, StreamError>>) -> TextStreamResult {
    TextStreamResult {
        body: stream::iter(items).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::from_millis(2),
    }
}

#[derive(Clone, Copy, Debug)]
enum Scenario {
    NullsDropped,
    DoneLast,
    ErrorTruncates,
    StreamHeaders,
    Incremental,
}

#[rstest]
#[case::nulls_dropped(Scenario::NullsDropped)]
#[case::done_last(Scenario::DoneLast)]
#[case::error_truncates(Scenario::ErrorTruncates)]
#[case::stream_headers(Scenario::StreamHeaders)]
#[case::incremental(Scenario::Incremental)]
#[tokio::test]
async fn text_streaming_text_stream_tests_behavior(#[case] scenario: Scenario) {
    match scenario {
        Scenario::NullsDropped => nulls_dropped().await,
        Scenario::DoneLast => done_last().await,
        Scenario::ErrorTruncates => error_truncates().await,
        Scenario::StreamHeaders => stream_headers().await,
        Scenario::Incremental => incremental().await,
    }
}

async fn nulls_dropped() {
    let answer = result(vec![Ok(chunk(
        r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"text-model","choices":[{"finish_reason":null,"index":0,"text":" Hello","logprobs":null}],"usage":{"completion_tokens":0,"prompt_tokens":0,"total_tokens":0}}"#,
    ))]);
    let response = render(answer, &deployment(), "call", Instant::now(), false).await;
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert!(text.starts_with("data: "), "{text}");
    let event_text = text.strip_suffix(DONE_FRAME).expect("done frame");
    let event: Json =
        serde_json::from_str(event_text.trim_start_matches("data: ").trim_end()).expect("event");
    let expected = chunk(
        r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"text-model","choices":[{"index":0,"text":" Hello"}],"usage":{"completion_tokens":0,"prompt_tokens":0,"total_tokens":0}}"#,
    );
    assert_eq!(event, expected);
}

async fn done_last() {
    let response = render(
        result(Vec::new()),
        &deployment(),
        "call",
        Instant::now(),
        false,
    )
    .await;
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    // the whole body of an empty stream is the closing frame the route takes from DONE_FRAME
    assert_eq!(String::from_utf8(body.to_vec()).expect("utf8"), DONE_FRAME);
}

async fn error_truncates() {
    let answer = result(vec![Err(StreamError::MissingChunk)]);
    let response = render(answer, &deployment(), "call", Instant::now(), false).await;
    to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap_err();
}

// a chunk's frame leaves the route as soon as the provider produces it, not when the stream ends
async fn incremental() {
    let (release, released) = oneshot::channel::<Result<Json, StreamError>>();
    let first = r#"{"choices":[{"index":0,"text":" Hello"}],"created":1,"id":"cmpl-1","model":"text-model","object":"text_completion"}"#;
    let second = r#"{"choices":[{"index":0,"text":" there"}],"created":2,"id":"cmpl-2","model":"text-model","object":"text_completion"}"#;
    let body = stream::once(async { Ok(chunk(first)) })
        .chain(stream::once(async move {
            released.await.expect("the provider's second chunk")
        }))
        .boxed();
    let answer = TextStreamResult {
        body,
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::from_millis(2),
    };
    let response = render(answer, &deployment(), "call", Instant::now(), false).await;
    let mut frames = response.into_body().into_data_stream();
    let first_bytes = timeout(Duration::from_secs(1), frames.next())
        .await
        .expect("the first frame waits for the provider's second chunk")
        .expect("frame")
        .expect("frame bytes");
    let first_text = String::from_utf8(first_bytes.to_vec()).expect("utf8");
    assert!(first_text.contains(r#""text":" Hello""#), "{first_text}");
    release.send(Ok(chunk(second))).expect("second chunk");
    let second_bytes = frames.next().await.expect("second frame").expect("bytes");
    let second_text = String::from_utf8(second_bytes.to_vec()).expect("utf8");
    assert!(second_text.contains(r#""text":" there""#), "{second_text}");
    let done = frames.next().await.expect("done frame").expect("bytes");
    assert_eq!(&*done, DONE_FRAME.as_bytes());
    assert!(frames.next().await.is_none());
}

async fn stream_headers() {
    let response = render(
        result(Vec::new()),
        &deployment(),
        "call",
        Instant::now(),
        false,
    )
    .await;
    let headers = response.headers();
    assert_eq!(headers["content-type"], "text/event-stream; charset=utf-8");
    assert_eq!(headers["cache-control"], "no-cache");
    assert_eq!(headers["x-accel-buffering"], "no");
}

#[test]
fn the_null_drop_keeps_a_null_inside_a_list() {
    let cleaned = without_nulls(
        serde_json::to_value(chunk(
            r#"{"a":null,"b":[null,{"c":null,"d":1}],"e":"keep"}"#,
        ))
        .expect("value"),
    );
    let expected =
        serde_json::to_value(chunk(r#"{"b":[null,{"d":1}],"e":"keep"}"#)).expect("value");
    assert_eq!(cleaned, expected);
}

// the chat executor and its one deployment, pointed at the fake provider at this address
fn chat_setup(address: SocketAddr) -> ChatExecutor {
    let source = format!(
        "model_list:\n  - {{model_name: chat-model, litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: k}}}}\n"
    );
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .expect("config");
    chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("executor")
}

// the provider's body for one stream request, read before it answers with an empty event stream
async fn provider_body(usage: StreamUsage, request: &str) -> Json {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let executor = chat_setup(address);
    let deployment = executor.deployments[0].clone();
    let parsed = ChatRequest::parse(request.as_bytes()).expect("chat request");
    let azure = Arc::new(Composition::default());
    let mut tasks = JoinSet::new();
    tasks.spawn(captured_request(listener));
    let upstream = provider_stream(
        &executor,
        &deployment,
        &parsed,
        ControlOptions::default(),
        StreamRoute {
            usage,
            anthropic: None,
            regional: None,
            self_hosted: None,
            subscription: None,
            azure: &azure,
        },
    )
    .await
    .expect("provider stream");
    drop(upstream);
    tasks
        .join_next()
        .await
        .expect("provider task")
        .expect("captured request")
}

// the request head and body a fake provider reads before it answers
async fn read_request(socket: &mut TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        received.push(socket.read_u8().await.expect("request head"));
    }
    let head = String::from_utf8(received).expect("head text");
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .expect("content length")
        .parse()
        .expect("numeric length");
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await.expect("request body");
    body
}

async fn captured_request(listener: TcpListener) -> Json {
    let (mut socket, _) = listener.accept().await.expect("accepted");
    let body = read_request(&mut socket).await;
    // an empty event stream: the provider decodes a stream and the test reads only the request
    socket
        .write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 0\r\n\r\n",
        )
        .await
        .expect("response head");
    serde_json::from_slice(&body).expect("request body json")
}

// the chat provider's two events, the last one left in the parser's buffer until the stream ends
async fn chat_events(listener: TcpListener) {
    let (mut socket, _) = listener.accept().await.expect("accepted");
    let _request = read_request(&mut socket).await;
    let events = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":null}]}\n"
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{events}",
        events.len()
    );
    socket
        .write_all(response.as_bytes())
        .await
        .expect("response");
}

// the chat executor, its one deployment and the chat stream request these tests send
async fn chat_stream_setup() -> (ChatExecutor, ChatDeployment, ChatRequest, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let executor = chat_setup(address);
    let deployment = executor.deployments[0].clone();
    let mut tasks = JoinSet::new();
    tasks.spawn(chat_events(listener));
    let parsed = ChatRequest::parse(
        br#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    )
    .expect("chat request");
    (executor, deployment, parsed, tasks)
}

// the chat provider's events reach the text route as the chunks the client reads, restamped with the caller's model
#[tokio::test]
async fn chat_stream_answer_decodes_the_chat_events() {
    let (executor, deployment, parsed, mut tasks) = chat_stream_setup().await;
    let (result, headers) = provider_stream(
        &executor,
        &deployment,
        &parsed,
        ControlOptions::default(),
        StreamRoute {
            usage: StreamUsage::Text,
            anthropic: None,
            regional: None,
            self_hosted: None,
            subscription: None,
            azure: &Arc::new(Composition::default()),
        },
    )
    .await
    .expect("provider stream");
    assert_eq!(headers["content-type"], "text/event-stream");
    let OperationResult::Stream(stream) = result else {
        panic!("the provider answers a stream");
    };
    let answer = chat_stream_answer(*stream, Some("client"), false, Duration::ZERO);
    let items = timeout(Duration::from_secs(5), answer.body.collect::<Vec<_>>())
        .await
        .expect("the stream ends within five seconds");
    let chunks: Vec<Json> = items.into_iter().collect::<Result<_, _>>().expect("chunks");
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    assert_eq!(text_field(&chunks[0], "model"), Some("client"));
    assert_eq!(chunk_content(&chunks[0]), Some("hello"));
    assert_eq!(chunk_content(&chunks[1]), Some("world"));
    tasks
        .join_next()
        .await
        .expect("provider task")
        .expect("provider");
}

#[tokio::test]
async fn chat_stream_answer_ends_on_a_provider_error_event() {
    let events = concat!(
        "data: {\"id\":\"c\",\"model\":\"m\",\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"error\":{\"message\":\"upstream failed\",\"type\":\"rate_limit_error\",\"param\":null,\"code\":429}}\n\n",
        "data: [DONE]\n\n"
    );
    let (status, _, body, _) = streamed_answer(TEXT_REQUEST, events).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    let output = frames(&text);
    assert_eq!(output.len(), 2, "{text}");
    assert!(output[0].contains("hello"));
    assert!(output[1].contains(r#""type":null"#), "{text}");
    assert!(output[1].contains(r#""code":"500""#), "{text}");
    assert!(output[1].contains(r#""param":null"#));
    let failed = r#""message":"upstream failed""#;
    assert!(output[1].contains(failed), "{text}");
    assert!(!text.contains("[DONE]"));
}

// A null error rides inside a normal chunk, and a provider failure becomes a generic message under its mapped type.
#[tokio::test]
async fn chat_stream_answer_sanitizes_a_provider_error_event() {
    let events = concat!(
        "data: {\"id\":\"c\",\"model\":\"m\",\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"kept\"}}],\"\\u0065rror\":null}\n\n",
        "data: {\"error\":{\"message\":\"upstream failed\",\"type\":\"rate_limit_error\",\"trusted\":true,\"param\":\"private-param\",\"code\":429,\"provider_details\":\"private-value\"}}\n\n",
        "data: [DONE]\n\n"
    );
    let (status, _, body, _) = streamed_answer(TEXT_REQUEST, events).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    let output = frames(&text);
    assert_eq!(output.len(), 2, "{text}");
    assert!(output[0].contains("kept"));
    assert!(output[1].contains(r#""type":null"#), "{text}");
    assert!(output[1].contains(r#""code":"500""#), "{text}");
    let failed = r#""message":"upstream failed""#;
    assert!(output[1].contains(failed), "{text}");
    assert!(!text.contains("private-param"));
    assert!(!text.contains("provider_details"), "{text}");
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("[DONE]"));
}

fn text_field<'json>(body: &'json Json, name: &str) -> Option<&'json str> {
    let Json::Object(fields) = body else {
        return None;
    };
    let Some(Json::Text(text)) = fields.get(name) else {
        return None;
    };
    Some(text)
}

// the content of a streamed chat chunk's first choice
fn chunk_content(chunk: &Json) -> Option<&str> {
    let Json::Object(fields) = chunk else {
        return None;
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return None;
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return None;
    };
    let Some(Json::Object(delta)) = choice.get("delta") else {
        return None;
    };
    let Some(Json::Text(text)) = delta.get("content") else {
        return None;
    };
    Some(text)
}

fn include_usage(body: &Json) -> Option<bool> {
    let Json::Object(fields) = body else {
        return None;
    };
    let Some(Json::Object(options)) = fields.get("stream_options") else {
        return None;
    };
    let Some(Json::Bool(chosen)) = options.get("include_usage") else {
        return None;
    };
    Some(*chosen)
}

// LiteLLM's _OUTPUT_TOKEN_LIMIT_ERROR_MARKER inside the provider's own sentence
const LIMIT_ERROR: &str = r#"{"error":{"message":"You could not finish the message because max_tokens or model output limit was reached. Please try again with higher max_tokens.","type":"invalid_request_error","param":"max_tokens","code":"invalid_request_error"}}"#;

// Copy so a helper that only reads the fields keeps it by value without clippy's needless_pass_by_value firing
#[derive(Clone, Copy)]
struct ProviderDeployment<'a> {
    model: &'a str,
    custom: &'a str,
    include: bool,
}

// one booted application whose chat deployment points at a loopback provider answering the given reply
async fn provider_answer(
    body: &str,
    reply: &str,
    path: &str,
    deployment: ProviderDeployment<'_>,
) -> (StatusCode, HeaderMap, Vec<u8>, Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let application = provider_application(
        address,
        deployment.model,
        deployment.custom,
        deployment.include,
    )
    .await;
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request");
    let (answered, sent) = tokio::join!(application.oneshot(request), answering(listener, reply));
    let response = answered.expect("response");
    let (status, headers, bytes) = (
        response.status(),
        response.headers().clone(),
        to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec(),
    );
    (status, headers, bytes, sent)
}

// the application whose one chat deployment sends to the loopback listener at this address
async fn provider_application(
    address: SocketAddr,
    model: &str,
    custom: &str,
    include: bool,
) -> Router {
    let environment = BTreeMap::new();
    let region = if custom == "bedrock" || model == BEDROCK {
        "aws_region_name: us-east-1, "
    } else {
        ""
    };
    let declared = if custom.is_empty() {
        String::new()
    } else {
        format!("custom_llm_provider: {custom}, ")
    };
    let source = format!(
        "general_settings: {{include_call_id_in_error_body: {include}}}\nmodel_list:\n  - {{model_name: chat-model, litellm_params: {{model: {model}, {region}{declared}api_base: 'http://{address}/v1', api_key: k}}}}\n"
    );
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .expect("config");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("executor");
    application(
        &config,
        executor,
        Arc::new(AtomicBool::new(false)),
        &TaskTracker::new(),
        Arc::new(PythonHooks::new(None)),
    )
    .await
    .expect("application")
}

// the provider's one answer, written as sent, and the body it was sent
async fn answering(listener: TcpListener, reply: &str) -> Vec<u8> {
    let (mut socket, _) = listener.accept().await.expect("accepted");
    let sent = read_request(&mut socket).await;
    socket.write_all(reply.as_bytes()).await.expect("response");
    sent
}

// the HTTP reply a fake provider writes for the one request it reads
fn provider_reply(status: &str, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\nx-request-id: upstream-answer\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

// the output-limit 400 LiteLLM repairs, and the body the route was asked with
async fn output_limit_answer(body: &str) -> (StatusCode, HeaderMap, Vec<u8>, Vec<u8>) {
    let reply = provider_reply("400 Bad Request", "application/json", LIMIT_ERROR);
    provider_answer(
        body,
        &reply,
        "/v1/completions",
        ProviderDeployment {
            model: "openai/gpt-4o",
            custom: "",
            include: false,
        },
    )
    .await
}

// the route's frames for one chat-deployment stream, with the body the provider was sent
async fn streamed_answer(body: &str, events: &str) -> (StatusCode, HeaderMap, Vec<u8>, Vec<u8>) {
    let reply = provider_reply("200 OK", "text/event-stream", events);
    provider_answer(
        body,
        &reply,
        "/v1/completions",
        ProviderDeployment {
            model: "openai/gpt-4o",
            custom: "",
            include: false,
        },
    )
    .await
}

#[derive(Deserialize)]
struct RecoveredText {
    object: String,
    model: String,
    choices: Vec<RecoveredChoice>,
    usage: RecoveredUsage,
}

#[derive(Deserialize)]
struct RecoveredChoice {
    text: Option<String>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct RecoveredUsage {
    prompt_tokens: u64,
    #[serde(rename = "completion_tokens")]
    completion: u64,
    #[serde(rename = "total_tokens")]
    total: u64,
}

#[derive(Deserialize)]
struct UsageFrame {
    usage: Option<RecoveredUsage>,
}

// the route's frames, each still carrying its data: prefix
fn frames(text: &str) -> Vec<&str> {
    text.split("\n\n")
        .filter(|frame| !frame.is_empty())
        .collect()
}

// convert_chat_to_text_completion's body as the route writes it: every field, both null details, no system_fingerprint
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveredCompletion {
    id: String,
    object: String,
    created: i64,
    model: String,
    choices: Vec<RecoveredLimitChoice>,
    usage: RecoveredLimitUsage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveredLimitChoice {
    text: String,
    index: i64,
    logprobs: Json,
    finish_reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecoveredLimitUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
    completion_tokens_details: Json,
    prompt_tokens_details: Json,
}

// a chat deployment on the completions route answers LiteLLM's length-truncated text completion, not a 500
#[tokio::test]
async fn a_chat_deployment_recovers_the_output_limit_on_the_completions_route() {
    let (status, headers, body, sent) =
        output_limit_answer(r#"{"model":"chat-model","prompt":"hello world"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["llm_provider-x-request-id"], "upstream-answer");
    let reply: RecoveredCompletion = serde_json::from_slice(&body).expect("reply");
    assert!(reply.id.starts_with("chatcmpl-"), "{}", reply.id);
    assert_eq!(reply.object, "text_completion");
    assert!(reply.created > 0, "{}", reply.created);
    assert_eq!(reply.model, "chat-model");
    assert_eq!(reply.choices.len(), 1);
    assert_eq!(reply.choices[0].text, "");
    assert_eq!(reply.choices[0].index, 0);
    assert_eq!(reply.choices[0].logprobs, Json::Null);
    assert_eq!(reply.choices[0].finish_reason, "length");
    assert!(reply.usage.prompt_tokens > 0);
    assert_eq!(reply.usage.completion_tokens, 0);
    assert_eq!(reply.usage.total_tokens, reply.usage.prompt_tokens);
    assert_eq!(reply.usage.completion_tokens_details, Json::Null);
    assert_eq!(reply.usage.prompt_tokens_details, Json::Null);
    let sent_text = String::from_utf8(sent).expect("sent body");
    assert!(sent_text.contains("\"messages\""), "{sent_text}");
}

// the streamed answer is the two recovered chat frames read as the route's text_completion chunks
#[tokio::test]
async fn a_chat_deployment_recovers_the_output_limit_on_the_completions_stream() {
    let (status, _headers, body, sent) =
        output_limit_answer(r#"{"model":"chat-model","prompt":"hello world","stream":true}"#).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).expect("utf8");
    let answer = frames(&text);
    assert_eq!(answer.len(), 3, "{text}");
    let first: RecoveredText =
        serde_json::from_str(answer[0].strip_prefix("data: ").expect("data prefix"))
            .expect("frame");
    assert_eq!(first.object, "text_completion");
    assert_eq!(first.model, "chat-model");
    assert_eq!(first.choices.len(), 1);
    assert_eq!(first.choices[0].text.as_deref(), Some(""));
    assert_eq!(first.choices[0].finish_reason, None);
    assert_eq!(first.usage.prompt_tokens, 0);
    assert_eq!(first.usage.completion, 0);
    assert_eq!(first.usage.total, 0);
    let second: RecoveredText =
        serde_json::from_str(answer[1].strip_prefix("data: ").expect("data prefix"))
            .expect("frame");
    assert_eq!(second.choices[0].text, None);
    assert_eq!(second.choices[0].finish_reason.as_deref(), Some("length"));
    assert_eq!(second.usage.total, 0);
    assert_eq!(answer[2], "data: [DONE]");
    let sent_text = String::from_utf8(sent).expect("sent body");
    assert!(sent_text.contains("\"stream\":true"), "{sent_text}");
    assert!(sent_text.contains("\"messages\""), "{sent_text}");
}

// the provider's usage chunk reaches the client only when the caller asked for usage
#[tokio::test]
async fn a_bridged_chat_stream_keeps_the_usage_frame_only_when_asked() {
    let events = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: [DONE]\n\n"
    );
    let (status, _headers, body, sent) = streamed_answer(
        r#"{"model":"chat-model","prompt":"hi","stream":true}"#,
        events,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let unasked = String::from_utf8(body).expect("utf8");
    assert_eq!(frames(&unasked).len(), 2, "{unasked}");
    let sent_text = String::from_utf8(sent).expect("sent body");
    assert!(sent_text.contains("\"stream\":true"), "{sent_text}");
    let (asked_status, _asked_headers, asked_body, _sent) = streamed_answer(
        r#"{"model":"chat-model","prompt":"hi","stream":true,"stream_options":{"include_usage":true}}"#,
        events,
    )
    .await;
    assert_eq!(asked_status, StatusCode::OK);
    let asked = String::from_utf8(asked_body).expect("utf8");
    let kept = frames(&asked);
    assert_eq!(kept.len(), 3, "{asked}");
    let usage: UsageFrame =
        serde_json::from_str(kept[1].strip_prefix("data: ").expect("data prefix"))
            .expect("usage frame");
    assert_eq!(usage.usage.map(|counts| counts.prompt_tokens), Some(3));
    assert_eq!(kept[2], "data: [DONE]");
}

// atext_completion sends the caller's own stream options only; the chat route's injected usage option is not its own
#[tokio::test]
async fn a_bridged_completion_stream_keeps_no_injected_usage_options() {
    let unasked = provider_body(
        StreamUsage::Text,
        r#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    )
    .await;
    assert_eq!(text_field(&unasked, "model"), Some("gpt-4o"));
    assert_eq!(include_usage(&unasked), None, "{unasked:?}");
    let chat = provider_body(
        StreamUsage::Chat,
        r#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    )
    .await;
    assert_eq!(include_usage(&chat), Some(true), "{chat:?}");
    let chosen = provider_body(
        StreamUsage::Text,
        r#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#,
    )
    .await;
    assert_eq!(include_usage(&chosen), Some(true), "{chosen:?}");
}

#[rstest]
#[case::first("", StatusCode::REQUEST_TIMEOUT)]
#[case::late(
    "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
    StatusCode::OK
)]
#[tokio::test]
async fn stalled_bedrock_body(#[case] opening: &str, #[case] status: StatusCode) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config=ConfigLoader{lookup:BTreeMap::new()}.load(&format!(
        "model_list:\n  - model_name: slow\n    litellm_params:\n      model: bedrock/chat_completions/test\n      api_key: trusted\n      api_base: 'http://{address}'\n      timeout: 0.5\n      aws_region_name: us-east-1\n"
    )).unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(3)).unwrap();
    let app = application(
        &config,
        executor,
        Arc::new(AtomicBool::new(false)),
        &TaskTracker::new(),
        Arc::new(PythonHooks::new(None)),
    )
    .await
    .unwrap();
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"model":"slow","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        ))
        .unwrap();
    let stalled = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _request = read_request(&mut socket).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 100\r\n\r\n").await.unwrap();
        socket.write_all(opening.as_bytes()).await.unwrap();
        socket
    };
    let (answer, _socket) = timeout(Duration::from_secs(8), async {
        tokio::join!(app.oneshot(request), stalled)
    })
    .await
    .unwrap();
    let response = answer.unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()["x-litellm-model-name"], BEDROCK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains(r#""code":"408""#), "{text}");
    assert!(text.contains(r#""type":null"#), "{text}");
    assert_eq!(text.contains("hello"), !opening.is_empty());
    assert_eq!(text.starts_with("data: "), !opening.is_empty());
    assert!(!text.contains("[DONE]"));
}

const TEXT_REQUEST: &str = r#"{"model":"chat-model","prompt":"hi","stream":true}"#;
const CHAT_REQUEST: &str =
    r#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const BEDROCK: &str = "bedrock/chat_completions/test";

#[rstest]
#[case::text_unprocessable("/v1/completions", TEXT_REQUEST, 422, 422, false)]
#[case::text_unavailable("/v1/completions", TEXT_REQUEST, 500, 503, true)]
#[case::chat_unprocessable("/v1/chat/completions", CHAT_REQUEST, 422, 422, false)]
#[case::chat_unavailable("/v1/chat/completions", CHAT_REQUEST, 500, 503, true)]
#[tokio::test]
async fn bedrock_error_response(
    #[case] path: &str,
    #[case] request: &str,
    #[case] input: u16,
    #[case] status: u16,
    #[case] include: bool,
) {
    let events =
        format!("data: {{\"error\":{{\"message\":\"private-value\",\"code\":{input}}}}}\n\n");
    let reply = provider_reply("200 OK", "text/event-stream", &events);
    let (code, headers, bytes, _) = provider_answer(
        request,
        &reply,
        path,
        ProviderDeployment {
            model: BEDROCK,
            custom: "",
            include,
        },
    )
    .await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(code.as_u16(), status, "{text}");
    assert_eq!(headers["content-type"], "application/json");
    // a JSON error never carries the buffering headers an SSE response adds
    assert!(!headers.contains_key("cache-control"), "{headers:?}");
    assert!(!headers.contains_key("x-accel-buffering"), "{headers:?}");
    assert_eq!(headers["x-litellm-model-name"], BEDROCK);
    assert!(text.contains(r#""type":null"#), "{text}");
    assert!(text.contains(&format!(r#""code":"{status}""#)));
    assert!(!text.contains("private-value"));
    let Json::Object(body) = chunk(&text) else {
        panic!("expected error envelope")
    };
    let error = body.get("error").unwrap();
    let id = headers["x-litellm-call-id"].to_str().unwrap();
    assert!(!id.is_empty());
    assert_eq!(text_field(error, "litellm_call_id"), include.then_some(id));
}

// The origin follows the provider dispatch resolved, so a custom_llm_provider override outranks the model prefix.
#[rstest]
#[case::bedrock_completions("bedrock", "chat_completions/test", "/v1/completions", TEXT_REQUEST)]
#[case::bedrock_chat(
    "bedrock",
    "chat_completions/test",
    "/v1/chat/completions",
    CHAT_REQUEST
)]
#[case::openai_completions("openai", "bedrock/foo", "/v1/completions", TEXT_REQUEST)]
#[case::openai_chat("openai", "bedrock/foo", "/v1/chat/completions", CHAT_REQUEST)]
#[tokio::test]
async fn custom_llm_provider_selects_the_stream_origin(
    #[case] custom: &str,
    #[case] model: &str,
    #[case] path: &str,
    #[case] request: &str,
) {
    // the typed Bedrock decoder answers its own envelope; the raw OpenAI event carries a key the sanitizer drops
    let events = if custom == "bedrock" {
        "data: {\"error\":{\"message\":\"Bedrock stream failed\",\"code\":422}}\n\n"
    } else {
        "data: {\"error\":{\"message\":\"Request timed out\",\"type\":\"invalid_request_error\",\"param\":\"messages\",\"code\":422,\"api_key\":\"sk-private\"}}\n\n"
    };
    let reply = provider_reply("200 OK", "text/event-stream", events);
    let (code, headers, bytes, _) = provider_answer(
        request,
        &reply,
        path,
        ProviderDeployment {
            model,
            custom,
            include: false,
        },
    )
    .await;
    let text = String::from_utf8(bytes).expect("utf8");
    if code == StatusCode::UNPROCESSABLE_ENTITY {
        // the Bedrock decoder answered its typed first-frame error as JSON
        assert_eq!(headers["content-type"], "application/json");
        assert!(!headers.contains_key("cache-control"), "{headers:?}");
        assert!(!headers.contains_key("x-accel-buffering"), "{headers:?}");
        assert!(text.contains("Bedrock stream failed"), "{text}");
        assert!(text.contains(r#""code":"422""#), "{text}");
    } else {
        // the shared dispatcher maps the raw event: the timeout answers 408 and the key-bearing fields leave
        assert_eq!(code.as_u16(), 200, "{path}: {text}");
        assert!(text.contains("408"), "{path}: {text}");
        assert!(text.contains("Request timed out"), "{path}: {text}");
        assert!(text.contains(r#""type":null"#), "{path}: {text}");
        assert!(text.contains(r#""param":null"#), "{path}: {text}");
        assert!(!text.contains("sk-private"), "{text}");
    }
}

#[tokio::test]
async fn bedrock_text_stream() {
    let reply = provider_reply(
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
    );
    let (status, _, bytes, _) = provider_answer(
        TEXT_REQUEST,
        &reply,
        "/v1/completions",
        ProviderDeployment {
            model: BEDROCK,
            custom: "",
            include: false,
        },
    )
    .await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains(r#""text":"hello""#), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#));
    assert!(text.ends_with(DONE_FRAME));
}

#[tokio::test]
async fn bedrock_text_completion_stream_delivers_frame_bytes() {
    let event = "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n"
        .as_bytes()
        .to_vec();
    let frames: Frames = stream::iter([Ok(event)]).boxed();
    let chunks = ChatChunks::new(
        OperationResult::BedrockChat(BedrockChatResult::Stream(frames)),
        &deployment(),
        String::from("chat-model"),
        false,
    )
    .expect("Bedrock text stream");
    let answer = frames_answer(chunks, HeaderMap::new(), Duration::ZERO);
    let delivered = answer
        .body
        .map(|item| item.expect("text completion chunk"))
        .collect::<Vec<_>>()
        .await;
    assert_eq!(delivered.len(), 1);
    let text = serde_json::to_string(&delivered[0]).expect("chunk json");
    assert_eq!(chunk_content(&delivered[0]), Some("hello"), "{text}");
}

#[tokio::test]
async fn bedrock_usage_summary() {
    let events = concat!(
        r#"data: {"id":"a","choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,"prompt_tokens_details":{"cached_tokens":2}}}"#,
        "\n\n",
        r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#,
        "\n\n"
    );
    let request = r#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
    let reply = provider_reply("200 OK", "text/event-stream", events);
    let (status, _, bytes, _) = provider_answer(
        request,
        &reply,
        "/v1/chat/completions",
        ProviderDeployment {
            model: BEDROCK,
            custom: "",
            include: false,
        },
    )
    .await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    let emitted = frames(&text);
    assert_eq!(emitted.len(), 4, "{text}");
    assert!(emitted[0].contains(r#""content":"hi""#));
    assert!(emitted[1].contains(r#""finish_reason":"stop""#));
    assert_eq!(text.matches(r#""usage":"#).count(), 1);
    assert!(emitted[2].contains(r#""cached_tokens":2"#), "{text}");
    assert!(emitted[2].contains(r#""total_tokens":7"#));
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":4}"#;
    assert!(emitted[2].contains(details), "{text}");
    assert_eq!(emitted[3], "data: [DONE]");
}

// The summary keeps a nested cache detail the typed chunk reader cannot decode, and the stream still ends cleanly.
#[tokio::test]
async fn bedrock_usage_keeps_nested_cache_creation_details() {
    let events = concat!(
        r#"data: {"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4,"prompt_tokens_details":{"cached_tokens":2,"cache_creation_token_details":{"ephemeral_5m_input_tokens":2}}}}"#,
        "\n\n",
        r#"data: {"id":"a","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#,
        "\n\n"
    );
    let request = r#"{"model":"chat-model","prompt":"hi","stream":true,"stream_options":{"include_usage":true}}"#;
    let reply = provider_reply("200 OK", "text/event-stream", events);
    let (status, _, bytes, _) = provider_answer(
        request,
        &reply,
        "/v1/completions",
        ProviderDeployment {
            model: BEDROCK,
            custom: "",
            include: false,
        },
    )
    .await;
    let text = String::from_utf8(bytes).expect("utf8");
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(
        text.contains(r#""cache_creation_token_details":{"ephemeral_5m_input_tokens":2}"#),
        "{text}"
    );
    assert!(text.contains(r#""total_tokens":7"#), "{text}");
    assert!(text.ends_with(DONE_FRAME), "{text}");
}

#[tokio::test]
async fn ordinary_provider_error() {
    let body = r#"{"upstream_time":{"secs":1,"nanos":0},"error":{"type":"invalid_request_error","message":"bad messages","param":"messages","code":"invalid_request_error"}}"#;
    let reply = provider_reply("400 Bad Request", "application/json", body);
    let (status, _, bytes, _) = provider_answer(
        CHAT_REQUEST,
        &reply,
        "/v1/chat/completions",
        ProviderDeployment {
            model: "openai/gpt-4o",
            custom: "",
            include: false,
        },
    )
    .await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains(r#""type":"invalid_request_error""#), "{text}");
    assert!(text.contains(r#""param":"messages""#), "{text}");
}

// exception_type maps a Bedrock throttling message to 429 before the proxy writes its error frame.
#[test]
fn throttling_maps_to_429() {
    let reported: Json =
        serde_json::from_str(r#"{"message":"ThrottlingException: slow down","code":400}"#)
            .expect("error object");
    let envelope = stream_error_envelope("bedrock", "bedrock/test", &reported);
    assert_eq!(envelope.error.message, "ThrottlingException: slow down");
    assert_eq!(envelope.error.code, WireField::Text(String::from("429")));
}
