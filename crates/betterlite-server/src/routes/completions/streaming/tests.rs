#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::message_utilities::response_streams::StreamError;
use betterlite_core::operation::text_stream::{TextStreamFailure, TextStreamResult};
use betterlite_error::envelope::WireField;
use betterlite_http_fixture::{reply::reply as upstream_reply, server::serve};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::text_completion_stream::{DONE_FRAME, without_nulls};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::operation::OperationResult;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_management::python_hooks::PythonHooks;
use futures_util::{StreamExt as _, stream};
use http::HeaderMap;
use rand::{SeedableRng as _, rngs::StdRng};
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

use super::chunks::chat_stream_answer;
use super::{StreamRoute, StreamUsage, provider_stream, render};
use crate::routes::chat::call_hooks::RouteCall;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::provider_call::Runtimes;
use crate::server::error::{STREAM_FAILURE_MESSAGE, stream_error_envelope};
use crate::server::shared_state::shared_from_process;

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

fn result(items: Vec<Result<Json, TextStreamFailure>>) -> TextStreamResult {
    TextStreamResult {
        body: stream::iter(items).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::from_millis(2),
    }
}

// a bare request's stream: no pre-call step ran, so no hook adds headers
async fn rendered(answer: TextStreamResult) -> Response {
    let call = RouteCall {
        id: "call",
        started: Instant::now(),
        include_call_id: false,
        stepped: None,
        exit: None,
    };
    render(answer, &deployment(), &call, None).await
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
    let response = rendered(answer).await;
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
    let response = rendered(result(Vec::new())).await;
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    // the whole body of an empty stream is the closing frame the route takes from DONE_FRAME
    assert_eq!(String::from_utf8(body.to_vec()).expect("utf8"), DONE_FRAME);
}

async fn error_truncates() {
    let missing = TextStreamFailure::Chunk(StreamError::MissingChunk);
    let answer = result(vec![Err(missing)]);
    let response = rendered(answer).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("failure answer");
    let text = String::from_utf8(body.to_vec()).expect("utf8");
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        text.contains("the provider failed while streaming"),
        "{text}"
    );
    assert!(text.ends_with(DONE_FRAME), "{text}");
}

// a chunk's frame leaves the route as soon as the provider produces it, not when the stream ends
async fn incremental() {
    let (release, released) = oneshot::channel::<Result<Json, TextStreamFailure>>();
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
    let response = rendered(answer).await;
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
    let response = rendered(result(Vec::new())).await;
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

// a stream route that reaches no runtime but the given Azure composition
fn bare_route(usage: StreamUsage, azure: &Arc<Composition>) -> StreamRoute<'_> {
    StreamRoute {
        usage,
        runtimes: Runtimes {
            anthropic: None,
            regional: None,
            self_hosted: None,
            subscription: None,
            azure,
            logging: None,
            legacy: None,
            system_messages_first: false,
        },
    }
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
        bare_route(usage, &azure),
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
async fn chat_stream_setup() -> (Arc<ChatExecutor>, ChatDeployment, ChatRequest, JoinSet<()>) {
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
    (Arc::new(executor), deployment, parsed, tasks)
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
        bare_route(StreamUsage::Text, &Arc::new(Composition::default())),
    )
    .await
    .expect("provider stream");
    assert_eq!(headers["content-type"], "text/event-stream");
    let OperationResult::Stream(stream) = result else {
        panic!("the provider answers a stream");
    };
    let answer = chat_stream_answer(*stream, Some("client"), false, Duration::ZERO, executor);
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

const CHAT_ERROR_EVENTS: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\ndata: {\"error\":{\"message\":\"upstream failed sk-private\",\"type\":\"rate_limit_error\",\"param\":null,\"code\":429}}\n\ndata: [DONE]\n\n";
const CHAT_NULL_ERROR_EVENTS: &str = "data: {\"id\":\"c\",\"model\":\"m\",\"object\":\"chat.completion.chunk\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"kept\"}}],\"\\u0065rror\":null}\n\ndata: {\"error\":{\"message\":\"upstream failed sk-private\",\"type\":\"rate_limit_error\",\"trusted\":true,\"param\":null,\"code\":429,\"provider_details\":\"private-value\"}}\n\ndata: [DONE]\n\n";

// A provider error inside a bridged chat stream ends the SSE answer with fixed gateway text under the mapped status.
#[rstest]
#[case::error_frame(CHAT_ERROR_EVENTS, "hello")]
#[case::null_then_error(CHAT_NULL_ERROR_EVENTS, "kept")]
#[tokio::test]
async fn chat_stream_answer_ends_on_a_provider_error_event(
    #[case] events: &str,
    #[case] content: &str,
) {
    let (status, _, body, _) = streamed_answer(TEXT_REQUEST, events).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    let output = frames(&text);
    assert_eq!(output.len(), 2, "{text}");
    assert!(output[0].contains(content), "{text}");
    assert!(output[1].contains(r#""type":"throttling_error""#), "{text}");
    assert!(output[1].contains(r#""code":"429""#), "{text}");
    assert!(output[1].contains(r#""param":null"#), "{text}");
    assert!(output[1].contains(STREAM_FAILURE_MESSAGE), "{text}");
    assert!(!text.contains("trusted"), "{text}");
    assert!(!text.contains("provider_details"), "{text}");
    assert!(!text.contains("private-value"), "{text}");
    assert!(!text.contains("sk-private"), "{text}");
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

// model, custom_llm_provider and include_call_id_in_error_body of the chat deployment a provider answer boots
type ProviderSetup<'deployment> = (&'deployment str, &'deployment str, bool);

const OPENAI_SETUP: ProviderSetup<'static> = ("openai/gpt-4o", "", false);
const BEDROCK_SETUP: ProviderSetup<'static> = (BEDROCK, "", false);

// one booted application whose chat deployment points at a loopback provider answering the given reply
async fn provider_answer(
    body: &str,
    reply: &str,
    path: &str,
    (model, custom, include): ProviderSetup<'_>,
) -> (StatusCode, HeaderMap, Vec<u8>, Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let application = provider_application(address, model, custom, include, None).await;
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
    timeout: Option<&str>,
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
        "general_settings: {{include_call_id_in_error_body: {include}}}\nmodel_list:\n  - {{model_name: chat-model, litellm_params: {{model: {model}, {region}{declared}{}api_base: 'http://{address}/v1', api_key: k}}}}\n",
        timeout.map_or_else(String::new, |seconds| format!("timeout: {seconds}, "))
    );
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source)
    .expect("config");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("executor");
    let shared =
        shared_from_process(&config, &executor, Arc::new(PythonHooks::new(None))).expect("shared");
    let (app, _state) = application(&config, executor, shared, &TaskTracker::new())
        .await
        .expect("application");
    app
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
    provider_answer(body, &reply, "/v1/completions", OPENAI_SETUP).await
}

// the route's frames for one chat-deployment stream, with the body the provider was sent
async fn streamed_answer(body: &str, events: &str) -> (StatusCode, HeaderMap, Vec<u8>, Vec<u8>) {
    let reply = provider_reply("200 OK", "text/event-stream", events);
    provider_answer(body, &reply, "/v1/completions", OPENAI_SETUP).await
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

// the provider adds no usage default on either route: the chat route's include_usage comes from the pre-call step, and a completion sends the caller's own options only
#[tokio::test]
async fn a_bridged_completion_stream_gets_no_provider_usage_default() {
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
    assert_eq!(include_usage(&chat), None, "{chat:?}");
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
#[case::finish(
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    StatusCode::OK
)]
#[tokio::test]
async fn stalled_bedrock_body(#[case] opening: &str, #[case] status: StatusCode) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = provider_application(address, BEDROCK, "", false, Some("0.5")).await;
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(CHAT_REQUEST))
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
    // a first event that is not an error keeps the SSE answer; the timeout frame then ends it without [DONE]
    assert_eq!(
        text.starts_with("data: "),
        status == StatusCode::OK,
        "{text}"
    );
    assert_eq!(text.contains("hello"), opening.contains("hello"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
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
    let (code, headers, bytes, _) =
        provider_answer(request, &reply, path, (BEDROCK, "", include)).await;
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

// Only catalogued OpenAI chat models take the completions bridge. Direct chat also accepts a conflicting prefix.
#[rstest]
#[case::bedrock_completions("bedrock", "chat_completions/test", "/v1/completions", TEXT_REQUEST)]
#[case::bedrock_chat(
    "bedrock",
    "chat_completions/test",
    "/v1/chat/completions",
    CHAT_REQUEST
)]
#[case::openai_completions("openai", "gpt-4o", "/v1/completions", TEXT_REQUEST)]
#[case::openai_chat("openai", "bedrock/foo", "/v1/chat/completions", CHAT_REQUEST)]
#[tokio::test]
async fn custom_llm_provider_selects_the_stream_origin(
    #[case] custom: &str,
    #[case] model: &str,
    #[case] path: &str,
    #[case] request: &str,
) {
    // the typed Bedrock decoder answers its own envelope; the raw OpenAI event embeds a credential in its timeout text
    let events = if custom == "bedrock" {
        "data: {\"error\":{\"message\":\"Bedrock stream failed\",\"code\":422}}\n\n"
    } else {
        "data: {\"error\":{\"message\":\"Request timed out sk-private\",\"type\":\"invalid_request_error\",\"param\":\"messages\",\"code\":422}}\n\n"
    };
    let reply = provider_reply("200 OK", "text/event-stream", events);
    let (code, headers, bytes, sent) =
        provider_answer(request, &reply, path, (model, custom, false)).await;
    let upstream = ChatRequest::parse(&sent).expect("upstream chat request");
    assert_eq!(upstream.messages.len(), 1, "{path}");
    assert!(upstream.stream, "{path}");
    let text = String::from_utf8(bytes).expect("utf8");
    assert_eq!(headers["content-type"], "application/json");
    assert!(!headers.contains_key("cache-control"), "{headers:?}");
    assert!(!headers.contains_key("x-accel-buffering"), "{headers:?}");
    if custom == "bedrock" {
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {text}");
        assert!(text.contains("Bedrock stream failed"), "{text}");
        assert!(text.contains(r#""code":"422""#), "{text}");
    } else {
        assert_eq!(code, StatusCode::REQUEST_TIMEOUT, "{path}: {text}");
        assert!(text.contains(STREAM_FAILURE_MESSAGE), "{path}: {text}");
        assert!(text.contains(r#""type":null"#), "{path}: {text}");
        assert!(text.contains(r#""param":null"#), "{path}: {text}");
        assert!(text.contains(r#""code":"408""#), "{path}: {text}");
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
    let (status, _, bytes, _) =
        provider_answer(TEXT_REQUEST, &reply, "/v1/completions", BEDROCK_SETUP).await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains(r#""text":"hello""#), "{text}");
    assert!(text.contains(r#""finish_reason":"stop""#));
    assert!(text.ends_with(DONE_FRAME));
}

#[tokio::test]
async fn ordinary_provider_error() {
    let body = r#"{"upstream_time":{"secs":1,"nanos":0},"error":{"type":"invalid_request_error","message":"bad messages","param":"messages","code":"invalid_request_error"}}"#;
    let reply = provider_reply("400 Bad Request", "application/json", body);
    let (status, _, bytes, _) =
        provider_answer(CHAT_REQUEST, &reply, "/v1/chat/completions", OPENAI_SETUP).await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
    assert!(text.contains(r#""type":"invalid_request_error""#), "{text}");
    assert!(text.contains(r#""param":"messages""#), "{text}");
}

// The provider's message only feeds classification; the client reads fixed gateway text under the mapped code.
#[rstest]
#[case::throttling(r#"{"message":"ThrottlingException: slow down"}"#, "429")]
#[case::denied(r#"{"message":"AccessDeniedException: sk-private"}"#, "403")]
#[case::timeout_credential(r#"{"message":"Request timed out sk-private"}"#, "408")]
#[case::unknown_credential(r#"{"message":"upstream failed sk-private"}"#, "500")]
#[case::object_without_message(r#"{"type":"AccessDeniedException","api_key":"sk-private"}"#, "500")]
#[test]
fn stream_errors_drop_the_provider_text_and_object(#[case] reported: &str, #[case] code: &str) {
    let parsed: Json = serde_json::from_str(reported).expect("error object");
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("redactor");
    let envelope = stream_error_envelope("bedrock", "bedrock/test", &parsed, &redactor, false);
    assert_eq!(envelope.error.message, STREAM_FAILURE_MESSAGE);
    assert_eq!(envelope.error.code, WireField::Text(String::from(code)));
    let wire = serde_json::to_string(&envelope).expect("envelope");
    assert!(!wire.contains("sk-private"), "{wire}");
}

// A raw provider error event is classified with the slug dispatch resolved, and its own text never reaches the client.
#[tokio::test]
async fn raw_provider_errors_use_the_resolved_slug() {
    let events = "data: {\"error\":{\"message\":\"ThrottlingException: slow down sk-private\",\"code\":400}}\n\n";
    let reply = provider_reply("200 OK", "text/event-stream", events);
    let setup = ("openai/gpt-4o", "amazon_nova", false);
    let (code, headers, bytes, _) =
        provider_answer(TEXT_REQUEST, &reply, "/v1/completions", setup).await;
    let text = String::from_utf8(bytes).expect("utf8");
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    assert_eq!(headers["content-type"], "application/json");
    assert!(text.contains(STREAM_FAILURE_MESSAGE), "{text}");
    assert!(!text.contains("ThrottlingException"), "{text}");
    assert!(!text.contains("sk-private"), "{text}");
}

// A timeout that follows a successful delta keeps the SSE answer, which then ends on the mapped error frame.
#[rstest]
#[case::completions("/v1/completions", TEXT_REQUEST)]
#[case::chat("/v1/chat/completions", CHAT_REQUEST)]
#[tokio::test]
async fn a_late_stream_timeout_keeps_the_sse_answer(#[case] path: &str, #[case] request: &str) {
    let events = concat!(
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"error\":{\"message\":\"Request timed out sk-private\"}}\n\n"
    );
    let reply = provider_reply("200 OK", "text/event-stream", events);
    let (code, _headers, bytes, _) = provider_answer(request, &reply, path, OPENAI_SETUP).await;
    let text = String::from_utf8(bytes).expect("utf8");
    assert_eq!(code, StatusCode::OK, "{text}");
    assert!(text.contains("hello"), "{text}");
    assert!(text.contains(STREAM_FAILURE_MESSAGE), "{text}");
    assert!(text.contains(r#""code":"408""#), "{text}");
    assert!(!text.contains("sk-private"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
}

const CONVERSE: &str = "bedrock/converse/anthropic.claude-3-sonnet-20240229-v1:0";
const CONVERSE_USAGE_REQUEST: &str = r#"{"model":"chat-model","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
const CONVERSE_METADATA_FRAME: &str = "AAAA3wAAAEuPia/5CzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5SjFjMkZuWlNJNmV5SnBibkIxZEZSdmEyVnVjeUk2TVRFc0ltOTFkSEIxZEZSdmEyVnVjeUk2TVRjc0luUnZkR0ZzVkc5clpXNXpJam95T0gwc0ltMWxkSEpwWTNNaU9uc2liR0YwWlc1amVVMXpJam8xZlgwPSJ9RdyDzQ==";
const CONVERSE_USAGE_SUMMARY: &str = r#"{"prompt_tokens":11,"completion_tokens":17,"total_tokens":28,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"prompt_tokens_details":{"cached_tokens":0,"text_tokens":11,"cache_write_tokens":0,"cache_creation_tokens":0},"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":17}}"#;
const CONVERSE_CACHED_FRAME: &str = "AAABHwAAAEutwJSHCzpldmVudC10eXBlBwAFY2h1bmsNOm1lc3NhZ2UtdHlwZQcABWV2ZW50DTpjb250ZW50LXR5cGUHABBhcHBsaWNhdGlvbi9qc29ueyJieXRlcyI6ImV5SjFjMkZuWlNJNmV5SnBibkIxZEZSdmEyVnVjeUk2TlN3aWIzVjBjSFYwVkc5clpXNXpJam8zTENKMGIzUmhiRlJ2YTJWdWN5STZNakFzSW1OaFkyaGxVbVZoWkVsdWNIVjBWRzlyWlc1eklqb3pMQ0pqWVdOb1pWZHlhWFJsU1c1d2RYUlViMnRsYm5NaU9qVjlMQ0p0WlhSeWFXTnpJanA3SW14aGRHVnVZM2xOY3lJNk5YMTkifbHRbgE=";
const CONVERSE_CACHED_SUMMARY: &str = r#"{"prompt_tokens":13,"completion_tokens":7,"total_tokens":20,"cache_creation_input_tokens":5,"cache_read_input_tokens":3,"prompt_tokens_details":{"cached_tokens":3,"text_tokens":5,"cache_write_tokens":5,"cache_creation_tokens":5},"completion_tokens_details":{"reasoning_tokens":0,"text_tokens":7}}"#;

// A Converse metadata event through the chat route carries LiteLLM's usage summary without its null modality counters.
#[rstest]
#[case::uncached(CONVERSE_METADATA_FRAME, CONVERSE_USAGE_SUMMARY)]
#[case::cached(CONVERSE_CACHED_FRAME, CONVERSE_CACHED_SUMMARY)]
#[tokio::test]
async fn converse_metadata_usage_omits_null_detail_counters(
    #[case] encoded: &str,
    #[case] summary: &str,
) {
    let frame = STANDARD.decode(encoded).unwrap();
    let mut reply = upstream_reply(
        "200 OK",
        &[("content-type", "application/vnd.amazon.eventstream")],
        &" ".repeat(frame.len()),
    );
    reply.truncate(reply.len().checked_sub(frame.len()).expect("padding"));
    reply.extend(frame);
    let serving = serve(reply, Duration::ZERO).expect("provider");
    let app = provider_application(serving.address, CONVERSE, "bedrock", false, None).await;
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(CONVERSE_USAGE_REQUEST))
        .expect("request");
    let response = app.oneshot(request).await.expect("response");
    let _sent = serving.finish().expect("provider");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).expect("utf8");
    let answer = frames(&text);
    assert_eq!(answer.len(), 3, "{text}");
    let event: Json = serde_json::from_str(answer[1].strip_prefix("data: ").expect("usage event"))
        .expect("usage json");
    let Json::Object(fields) = event else {
        panic!("usage frame object");
    };
    let usage = fields.get("usage").expect("usage");
    let expected: Json = serde_json::from_str(summary).expect("expected usage");
    assert_eq!(usage, &expected, "{text}");
}
mod provider;
