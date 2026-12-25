use std::collections::BTreeMap;
use std::io;
use std::str::from_utf8;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::regional_host_keys::Environment;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::bedrock_dispatch::frames::projection::{self, UsageMode};
use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest, Upstream};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::stream_frames;
use crate::stream_frames::{ProviderOrigin, StreamUsageState};

use super::super::execute::upload_credentials;
use super::super::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use super::super::{Call, Regional, RegionalResult};
use super::{catalog, client, config, deployment};

fn built_runtime() -> Arc<RegionalRuntime> {
    Arc::new(
        RegionalRuntime::new(&config(), &client(), Arc::new(ModelCatalog::default()))
            .expect("the runtime"),
    )
}

fn token_runtime() -> Arc<RegionalRuntime> {
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([(
            String::from("GIGACHAT_ACCESS_TOKEN"),
            String::from("route-token"),
        )]),
    }
    .load("model_list: []\n")
    .expect("the config");
    Arc::new(
        RegionalRuntime::new(&loaded, &client(), Arc::new(ModelCatalog::default()))
            .expect("the runtime"),
    )
}

fn regional_entry(model: &str, api_base: &str, runtime: Arc<RegionalRuntime>) -> Deployment {
    let mut entry = deployment();
    entry.model = String::from(model);
    entry.api_base = String::from(api_base);
    entry.api_key = Some(SecretString::from("route-key"));
    entry.regional = Some(runtime);
    entry.model_id = Some(String::from("dep-regional"));
    entry
}

const CHAT: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"temperature":0.2}"#;
const STREAM_CHAT: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#;

fn chat_request(body: &'static [u8], stream: bool) -> OperationRequest {
    let operation = Box::new(ChatOperation {
        model: String::from("up"),
        request: ChatRequest::parse(body).expect("a chat request"),
        control: ControlOptions::default(),
    });
    if stream {
        return OperationRequest::Stream(operation);
    }
    OperationRequest::Chat(operation)
}

fn prepared_call(prepared: &PreparedRequest) -> &Call {
    let PreparedRequest::Regional(regional) = prepared else {
        panic!("a regional prepared request");
    };
    &regional.call
}

fn sent_body(chat: &PreparedChat) -> String {
    String::from_utf8(chat.http.body.clone()).expect("the sent body")
}

// GigaChat's OpenAI names run through map_openai_params, and the call keeps the deployment's own base.
#[test]
fn a_gigachat_call_maps_its_options_and_keeps_the_deployment_base() {
    let entry = regional_entry("GigaChat-2", "https://host", built_runtime());
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(&chat_request(CHAT, false), &entry, &catalog())
        .expect("the prepared GigaChat call");
    let Call::Gigachat(call) = prepared_call(&prepared) else {
        panic!("a GigaChat call");
    };
    assert_eq!(call.call.api_base.as_deref(), Some("https://host"));
    let options = serde_json::to_string(&call.call.optional_params).expect("the options text");
    assert!(options.contains("\"temperature\":0.2"), "{options}");
    assert!(options.contains("\"stream\":false"), "{options}");
}

#[test]
fn gigachat_prepared_debug_redacts_supplied_authorization() {
    let entry = regional_entry("GigaChat-2", "https://host", built_runtime());
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(
            &chat_request(
                br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"Authorization":"Bearer gigachat-sentinel"}}"#,
                false,
            ),
            &entry,
            &catalog(),
        )
        .expect("the prepared GigaChat call");
    let Call::Gigachat(call) = prepared_call(&prepared) else {
        panic!("a GigaChat call");
    };
    assert_eq!(
        call.call
            .headers
            .as_ref()
            .unwrap()
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer gigachat-sentinel")
    );
    let printed = format!("{prepared:?}");
    assert!(printed.contains("GigachatCall"));
    assert!(printed.contains("Chat([REDACTED])"));
    assert!(!printed.contains("gigachat-sentinel"), "{printed}");
}

#[test]
fn nlp_cloud_prepared_debug_redacts_the_deployment_token() {
    let entry = regional_entry("chatdolphin", "https://host/", built_runtime());
    let prepared = Provider::Regional(Regional::NlpCloud)
        .prepare(&chat_request(CHAT, false), &entry, &catalog())
        .expect("the prepared NLP Cloud call");
    let Call::NlpCloud(call) = prepared_call(&prepared) else {
        panic!("an NLP Cloud call");
    };
    let authorization = call.chat.http.headers.get("authorization").unwrap();
    assert_eq!(authorization, "Token route-key");
    assert!(authorization.is_sensitive());
    let printed = format!("{prepared:?}");
    assert!(!printed.contains("route-key"), "{printed}");
}

// A buffered MiniMax body carries the router's stream flag and gains no usage options.
#[test]
fn a_buffered_minimax_call_carries_the_stream_flag_and_no_options() {
    let entry = regional_entry("MiniMax-M2", "https://host", built_runtime());
    let prepared = Provider::Regional(Regional::Minimax)
        .prepare(&chat_request(CHAT, false), &entry, &catalog())
        .expect("the prepared MiniMax call");
    let Call::Minimax(chat) = prepared_call(&prepared) else {
        panic!("a MiniMax call");
    };
    assert_eq!(chat.http.url.as_str(), "https://host/v1/chat/completions");
    let body = sent_body(chat);
    assert!(body.contains("\"temperature\":0.2"), "{body}");
    assert!(body.contains("\"stream\":false"), "{body}");
    assert!(!body.contains("stream_options"), "{body}");
}

// _complete_minimax posts through base_llm_http_handler, which adds no stream_options of its own
#[rstest]
#[case::unasked(STREAM_CHAT, None)]
#[case::caller_false(
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    Some("\"stream_options\":{\"include_usage\":false}")
)]
fn a_streaming_minimax_call_sends_only_the_callers_stream_options(
    #[case] request: &'static [u8],
    #[case] expected: Option<&str>,
) {
    let entry = regional_entry("MiniMax-M2", "https://host", built_runtime());
    let prepared = Provider::Regional(Regional::Minimax)
        .prepare(&chat_request(request, true), &entry, &catalog())
        .expect("the prepared MiniMax stream");
    let Call::Minimax(chat) = prepared_call(&prepared) else {
        panic!("a MiniMax stream");
    };
    let body = sent_body(chat);
    assert!(body.contains("\"stream\":true"), "{body}");
    match expected {
        Some(options) => assert!(body.contains(options), "{body}"),
        None => assert!(!body.contains("stream_options"), "{body}"),
    }
}

fn credentials_call(api_key: Option<&str>) -> CompletionCall {
    CompletionCall {
        model: String::from("GigaChat-2"),
        stream: None,
        acompletion: true,
        api_base: None,
        api_key: api_key.map(SecretString::from),
        custom_llm_provider: String::from("gigachat"),
        headers: None,
        litellm_params: Object::new(),
        optional_params: Object::new(),
        messages: Vec::new(),
        timeout: None,
        provider_config: None,
    }
}

// validate_environment's chain gives the uploader the first credential that is not empty.
#[test]
fn the_first_non_empty_gigachat_credential_is_the_uploader_credential() {
    let keys = Environment {
        gigachat_api_key: Some(SecretString::from("api-key")),
        gigachat_credentials: Some(SecretString::from("credential")),
        nlp_cloud_api_key: None,
        nlp_cloud_api_base: None,
        minimax_api_key: None,
        minimax_api_base: None,
        ark_api_key: None,
        volcengine_api_key: None,
        volcengine_api_base: None,
        ark_api_base: None,
        dashscope_api_key: None,
        dashscope_base: None,
        dashscope_rerank_base: None,
        dashscope_image_base: None,
        qwencloud_key: None,
        qwencloud_base: None,
        qwencloud_rerank_base: None,
        qwencloud_image_base: None,
        qwen_ai_platform_key: None,
        qwen_ai_platform_base: None,
        qwen_ai_platform_rerank_base: None,
        qwen_ai_platform_image_base: None,
        modelscope_api_base: None,
        modelscope_api_key: None,
        tencent_api_base: None,
        tencent_api_key: None,
    };
    let call = credentials_call(Some("call-key"));
    let chosen = upload_credentials(&call, &keys).expect("the call credential");
    assert_eq!(chosen.expose_secret(), "call-key");
    let empty = credentials_call(Some(""));
    let fallback = upload_credentials(&empty, &keys).expect("the environment credential");
    assert_eq!(fallback.expose_secret(), "credential");
}

async fn loopback() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let address = listener.local_addr().expect("the address");
    (listener, format!("http://{address}"))
}

async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.expect("the request head"));
    }
    let text = String::from_utf8(head).expect("the request head text");
    let length = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream
        .read_exact(&mut body)
        .await
        .expect("the request body");
    (text, body)
}

async fn serve_once(listener: TcpListener, response: &str) -> (String, Vec<u8>) {
    let (mut stream, _peer) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the connection wait")
        .expect("the connection");
    let (head, body) = read_request(&mut stream).await;
    stream
        .write_all(response.as_bytes())
        .await
        .expect("the reply");
    (head, body)
}

fn reply(status: u16, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn install(&self) -> DefaultGuard {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(Level::DEBUG)
            .with_writer(self.clone())
            .finish();
        set_default(subscriber)
    }

    fn has(&self, needle: &str) -> bool {
        let log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        from_utf8(&log).is_ok_and(|text| text.contains(needle))
    }

    fn count(&self, needle: &str) -> usize {
        let log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        from_utf8(&log).map_or(0, |text| text.matches(needle).count())
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut log = self
            .0
            .lock()
            .map_err(|_error| io::Error::other("the captured log lock"))?;
        log.extend_from_slice(buf);
        drop(log);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

const GIGACHAT_ERROR: &str = r#"{"message":"the model is overloaded","status":500}"#;

// A GigaChat error answers its own status and body, and the arm posts the raw response only then.
#[tokio::test]
async fn gigachat_answers_an_upstream_error_with_its_status_and_posts_it() {
    let (listener, api_base) = loopback().await;
    let entry = regional_entry("GigaChat-2", &api_base, token_runtime());
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(&chat_request(CHAT, false), &entry, &catalog())
        .expect("the prepared GigaChat call");
    let captured = Captured::default();
    let _guard = captured.install();
    let provider = Provider::Regional(Regional::Gigachat);
    let client = client();
    let raw_reply = reply(500, "application/json", GIGACHAT_ERROR);
    let (result, _sent) = tokio::join!(
        provider.execute(&client, &prepared, &entry),
        serve_once(listener, &raw_reply),
    );
    let Err(OperationError::Provider { response }) = result else {
        panic!("the provider error");
    };
    assert_eq!(response.status, 500);
    assert_eq!(response.body, GIGACHAT_ERROR.as_bytes());
    assert!(captured.has("RAW RESPONSE"));
    assert!(captured.has("the model is overloaded"));
}

const GIGACHAT_STREAM: &str = concat!(
    r#"data: {"choices":[{"index":0,"delta":{"content":"hello"},"finish_reason":null}],"created":1700000000,"model":"GigaChat-2"}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"created":1700000000,"model":"GigaChat-2","usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

const GIGACHAT_TOOL_STREAM: &str = concat!(
    r#"data: {"choices":[{"index":0,"delta":{"role":"assistant","content":"Checking the clock."},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"choices":[{"index":0,"delta":{"function_call":{"name":"current_time","arguments":{}}},"finish_reason":"function_call"}],"usage":{"prompt_tokens":12,"completion_tokens":6,"total_tokens":18,"precached_prompt_tokens":4}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

async fn gigachat_frames(input: &'static [u8], events: &str) -> String {
    let (listener, api_base) = loopback().await;
    let entry = regional_entry("GigaChat-2", &api_base, token_runtime());
    let provider = Provider::Regional(Regional::Gigachat);
    let prepared = provider
        .prepare(&chat_request(input, true), &entry, &catalog())
        .expect("the prepared GigaChat stream");
    let client = client();
    let response = reply(200, "text/event-stream", events);
    let (upstream, _sent) = tokio::join!(
        provider.execute(&client, &prepared, &entry),
        serve_once(listener, &response),
    );
    let stream = upstream.expect("the upstream stream");
    let OperationResult::Regional(RegionalResult::Stream(mut frames)) = provider
        .decode(&prepared, stream)
        .expect("the regional stream")
    else {
        panic!("a regional stream");
    };
    let written = timeout(Duration::from_secs(5), async {
        let mut bytes = Vec::new();
        while let Some(frame) = frames.next().await {
            bytes.extend_from_slice(&frame.expect("a frame"));
        }
        bytes
    })
    .await
    .expect("the stream ends");
    String::from_utf8(written).unwrap()
}

// GigaChat's native SSE events become the data frames the route relays.
#[tokio::test]
async fn gigachat_streams_the_frames_of_its_native_reply() {
    let text = gigachat_frames(STREAM_CHAT, GIGACHAT_STREAM).await;
    assert!(text.contains("hello"), "{text}");
}

async fn tool_frames(input: &'static [u8]) -> Vec<Object> {
    let text = gigachat_frames(input, GIGACHAT_TOOL_STREAM).await;
    let frames: Vec<Object> = text
        .split_terminator("\n\n")
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect();
    let finish = r#"[{"index":0,"delta":{},"finish_reason":"tool_calls"}]"#;
    assert_eq!(
        frames[2]["choices"],
        serde_json::from_str::<Json>(finish).unwrap()
    );
    assert!(
        frames
            .iter()
            .take(3)
            .all(|frame| !frame.contains_key("usage"))
    );
    frames
}

#[tokio::test]
async fn stream_end_writes_the_usage_chunk_after_the_finish_chunk() {
    let frames = tool_frames(STREAM_USAGE_CHAT).await;
    assert_eq!(frames.len(), 4);
    let choices = r#"[{"index":0,"delta":{}}]"#;
    let usage = r#"{"completion_tokens":6,"prompt_tokens":16,"prompt_tokens_details":{"cached_tokens":4},"total_tokens":22}"#;
    assert_eq!(
        frames[3]["choices"],
        serde_json::from_str::<Json>(choices).unwrap()
    );
    assert_eq!(
        frames[3]["usage"],
        serde_json::from_str::<Json>(usage).unwrap()
    );
}

#[tokio::test]
async fn stream_end_without_include_usage_stops_at_the_finish_chunk() {
    let frames = tool_frames(STREAM_CHAT).await;
    assert_eq!(frames.len(), 3);
}

#[tokio::test]
async fn stream_end_after_a_source_error_skips_finish_and_usage() {
    let request = ChatRequest::parse(STREAM_USAGE_CHAT).unwrap();
    let source = stream::iter([
        Err::<ProviderChunk, _>("disconnected"),
        Err("another error"),
    ]);
    let mut frames = stream_frames::frames(source, "gigachat", &request, "GigaChat-2");
    assert!(matches!(frames.next().await, Some(Err(HttpError::Timeout))));
    assert!(frames.next().await.is_none());
}

// The relay's typed reader fills completion details for a simple wrapped stream and keeps supplied prompt details.
#[test]
fn typed_projection_fills_a_simple_wrapped_usage_chunk() {
    let event = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22,"prompt_tokens_details":{"cached_tokens":4}}}"#;
    let chunk = projection::frame(event.as_bytes(), "m", true, UsageMode::Typed)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""cached_tokens":4"#), "{text}");
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":6}"#;
    assert!(text.contains(details), "{text}");
    let omitted = projection::frame(event.as_bytes(), "m", false, UsageMode::Typed)
        .expect("a frame")
        .expect("a chunk");
    let omitted_text = serde_json::to_string(&omitted).expect("json");
    assert!(!omitted_text.contains("usage"), "{omitted_text}");
}

// A text stream stays simple across frames, so its closing usage gets the filled completion details.
#[test]
fn typed_projection_fills_details_for_a_text_stream() {
    let mut state = StreamUsageState::default();
    let text_event = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hello"}}]}"#;
    let first = projection::typed_frame(text_event.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(first_text.contains(r#""content":"hello""#), "{first_text}");
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = projection::typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":6}"#;
    assert!(text.contains(details), "{text}");
}

// A function call makes the stream non-simple, so its closing usage omits completion details.
#[test]
fn typed_projection_omits_details_for_a_function_call_stream() {
    let mut state = StreamUsageState::default();
    let call = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"function_call":{"name":"current_time","arguments":""}}}]}"#;
    let first = projection::typed_frame(call.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(first_text.contains("current_time"), "{first_text}");
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = projection::typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""total_tokens":22"#), "{text}");
    assert!(!text.contains("completion_tokens_details"), "{text}");
}

// A reasoning stream stays non-simple and counts the reasoning tokens into its completion details.
#[test]
fn typed_projection_counts_reasoning_tokens() {
    let mut state = StreamUsageState::default();
    let reasoning = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"hello"}}]}"#;
    let first = projection::typed_frame(reasoning.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(
        first_text.contains(r#""reasoning_content":"hello""#),
        "{first_text}"
    );
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9}}"#;
    let chunk = projection::typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":1,"text_tokens":4}"#;
    assert!(text.contains(details), "{text}");
}

// Null values on the non-text delta fields leave the stream simple, as LiteLLM checks them against None.
#[test]
fn typed_projection_keeps_null_delta_fields_simple() {
    let mut state = StreamUsageState::default();
    let delta = r#"{"content":"hi","tool_calls":null,"function_call":null,"reasoning_content":null,"thinking_blocks":null,"annotations":null,"audio":null,"images":null,"provider_specific_fields":null}"#;
    let event = format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{{"index":0,"delta":{delta}}}]}}"#
    );
    let first = projection::typed_frame(event.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    assert!(serde_json::to_string(&first).expect("json").contains("hi"));
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = projection::typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":6}"#;
    assert!(text.contains(details), "{text}");
}

// Any one non-null field on the eight non-text delta fields makes the stream non-simple and omits details.
#[rstest]
#[case::tool_calls(
    "tool_calls",
    r#"[{"index":0,"id":"call_1","type":"function","function":{"name":"f","arguments":""}}]"#
)]
#[case::function_call("function_call", r#"{"name":"f","arguments":""}"#)]
#[case::empty_reasoning("reasoning_content", r#""""#)]
#[case::thinking_blocks("thinking_blocks", "[]")]
#[case::annotations("annotations", "[]")]
#[case::audio("audio", "{}")]
#[case::images("images", "[]")]
#[case::provider_fields("provider_specific_fields", "{}")]
fn typed_projection_omits_details_for_every_non_text_delta(
    #[case] field: &str,
    #[case] value: &str,
) {
    let mut state = StreamUsageState::default();
    let event = format!(
        r#"{{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{{"index":0,"delta":{{"{field}":{value}}}}}]}}"#
    );
    projection::typed_frame(event.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = projection::typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(
        !text.contains("completion_tokens_details"),
        "{field}: {text}"
    );
}

// Reasoning on a later choice is not collected when the first choice carries none, matching LiteLLM's chunk filter.
#[test]
fn typed_projection_ignores_reasoning_on_a_later_choice() {
    let mut state = StreamUsageState::default();
    let event = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":null}},{"index":1,"delta":{"reasoning_content":"hello"}}]}"#;
    projection::typed_frame(event.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = projection::typed_frame(usage.as_bytes(), "m", true, &mut state)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""total_tokens":22"#), "{text}");
    assert!(!text.contains("completion_tokens_details"), "{text}");
}

// A provider origin keeps its slug for error envelopes and shares one usage state across its frames.
#[test]
fn provider_origin_keeps_its_slug_and_usage_state() {
    let origin = ProviderOrigin::new("gigachat");
    assert_eq!(origin.slug, "gigachat");
    let event = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"function_call":{"name":"current_time","arguments":""}}}]}"#;
    let first = origin
        .project_frame(event.as_bytes(), "m", true)
        .expect("a frame")
        .expect("a chunk");
    let first_text = serde_json::to_string(&first).expect("json");
    assert!(first_text.contains("current_time"), "{first_text}");
    let usage = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{}}],"usage":{"prompt_tokens":16,"completion_tokens":6,"total_tokens":22}}"#;
    let chunk = origin
        .project_frame(usage.as_bytes(), "m", true)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(text.contains(r#""total_tokens":22"#), "{text}");
    assert!(!text.contains("completion_tokens_details"), "{text}");
}

// A usage-only upstream frame still gets the client choice and completion details the typed reader builds.
#[test]
fn typed_projection_completes_a_usage_only_frame() {
    let event = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
    let chunk = projection::frame(event.as_bytes(), "m", true, UsageMode::Typed)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    assert!(
        text.contains(r#""choices":[{"index":0,"delta":{}}]"#),
        "{text}"
    );
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":1}"#;
    assert!(text.contains(details), "{text}");
    let malformed = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{}}"#;
    let error = projection::frame(malformed.as_bytes(), "m", true, UsageMode::Typed)
        .expect_err("a malformed usage object is refused");
    assert!(error.to_string().contains("prompt_tokens"), "{error}");
}

// Bedrock's grafted usage still fills the completion details its summary leaves out.
#[test]
fn grafted_projection_fills_missing_completion_details() {
    let event = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"hi"}}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
    let chunk = projection::frame(event.as_bytes(), "m", true, UsageMode::Grafted)
        .expect("a frame")
        .expect("a chunk");
    let text = serde_json::to_string(&chunk).expect("json");
    let details = r#""completion_tokens_details":{"reasoning_tokens":0,"text_tokens":1}"#;
    assert!(text.contains(details), "{text}");
    let omitted = projection::frame(event.as_bytes(), "m", false, UsageMode::Grafted)
        .expect("a frame")
        .expect("a chunk");
    let omitted_text = serde_json::to_string(&omitted).expect("json");
    assert!(!omitted_text.contains("usage"), "{omitted_text}");
}

const DASHSCOPE_ERROR: &str = r#"{"error":{"message":"the model is overloaded","code":500}}"#;
const DASHSCOPE_REPLY: &str = r#"{"id":"chat-1","object":"chat.completion","created":1700000000,"model":"qwen-max","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const STREAM_USAGE_CHAT: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;

// The posted headers keep every readable value and drop one HTTP cannot write as text.
#[test]
fn header_map_keeps_readable_values_and_drops_binary_ones() {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("req-1"));
    let binary = HeaderValue::from_bytes(b"\xff\xfe").expect("the header value");
    headers.insert("x-binary", binary);
    let mapped = super::super::execute::header_map(&headers);
    assert_eq!(
        mapped.get("x-request-id").map(String::as_str),
        Some("req-1")
    );
    assert!(!mapped.contains_key("x-binary"));
}

// The compatible arm posts a provider error's raw response and posts nothing after a success.
#[tokio::test]
async fn a_compatible_call_posts_the_raw_response_only_on_an_error() {
    let (failed_listener, failed_base) = loopback().await;
    let failed_entry = regional_entry("qwen-plus", &failed_base, built_runtime());
    let provider = Provider::Regional(Regional::Dashscope);
    let failed_prepared = provider
        .prepare(&chat_request(CHAT, false), &failed_entry, &catalog())
        .expect("the prepared DashScope call");
    let captured = Captured::default();
    let _guard = captured.install();
    let client = client();
    let error_reply = reply(500, "application/json", DASHSCOPE_ERROR);
    let (error_result, _error_sent) = tokio::join!(
        provider.execute(&client, &failed_prepared, &failed_entry),
        serve_once(failed_listener, &error_reply),
    );
    let failed_upstream = error_result.expect("the upstream");
    let Err(error) = provider.decode(&failed_prepared, failed_upstream) else {
        panic!("the provider error");
    };
    assert!(
        matches!(error, OperationError::Provider { .. }),
        "{error:?}"
    );
    assert!(captured.has("RAW RESPONSE"));
    assert!(captured.has("the model is overloaded"));
    let posts = captured.count("RAW RESPONSE");

    let (answered_listener, answered_base) = loopback().await;
    let answered_entry = regional_entry("qwen-plus", &answered_base, built_runtime());
    let answered_prepared = provider
        .prepare(&chat_request(CHAT, false), &answered_entry, &catalog())
        .expect("the prepared DashScope call");
    let answered = reply(200, "application/json", DASHSCOPE_REPLY);
    let (reply_result, _answered_sent) = tokio::join!(
        provider.execute(&client, &answered_prepared, &answered_entry),
        serve_once(answered_listener, &answered),
    );
    let replied = reply_result.expect("the upstream");
    provider
        .decode(&answered_prepared, replied)
        .expect("the chat reply");
    assert_eq!(captured.count("RAW RESPONSE"), posts);
}

// The client's include_usage reaches the frames writer, so the closing GigaChat chunk carries the usage.
#[tokio::test]
async fn gigachat_frames_carry_usage_when_the_client_asks() {
    let text = gigachat_frames(STREAM_USAGE_CHAT, GIGACHAT_STREAM).await;
    assert!(text.contains("\"usage\":{"), "{text}");
    assert!(text.contains("\"prompt_tokens\""), "{text}");
}

const GIGACHAT_REPLY: &str = r#"{"id":"reply-1","created":123,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

// The buffered reply is named for the model the client asked for, not for the deployment's provider model.
#[test]
fn a_buffered_gigachat_reply_is_named_for_the_model_the_client_asked_for() {
    let entry = regional_entry("GigaChat-2", "https://host", built_runtime());
    let provider = Provider::Regional(Regional::Gigachat);
    let prepared = provider
        .prepare(&chat_request(CHAT, false), &entry, &catalog())
        .expect("the prepared GigaChat call");
    let upstream = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: GIGACHAT_REPLY.as_bytes().to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::AiohttpOpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(upstream))
        .expect("the decoded reply")
    else {
        panic!("an aiohttp OpenAI chat reply");
    };
    assert_eq!(reply.model.as_deref(), Some("g"));
    assert_eq!(reply.choices[0].message.content.as_deref(), Some("hello"));
}

// The text route's marker keeps an unnamed stream out of a buffered call and never reaches the provider's options.
#[test]
fn the_text_route_marker_keeps_a_buffered_stream_absent() {
    let entry = regional_entry("GigaChat-2", "https://host", built_runtime());
    let OperationRequest::Chat(mut operation) = chat_request(CHAT, false) else {
        panic!("a chat operation");
    };
    operation.request.passthrough.insert(
        String::from(TEXT_COMPLETION_STREAM_ABSENT),
        serde_json::Value::Bool(true),
    );
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(&OperationRequest::Chat(operation), &entry, &catalog())
        .expect("the prepared marked call");
    let PreparedRequest::Regional(regional) = &prepared else {
        panic!("a regional prepared request");
    };
    assert!(!regional.stream);
    let Call::Gigachat(call) = &regional.call else {
        panic!("a GigaChat call");
    };
    let options = serde_json::to_string(&call.call.optional_params).expect("the options text");
    assert!(!options.contains("\"stream\""), "{options}");
    assert!(
        !options.contains(TEXT_COMPLETION_STREAM_ABSENT),
        "{options}"
    );
}

// A chat client that sends the bridge's marker by hand never turns its stream buffered.
#[test]
fn a_chat_client_marker_never_turns_a_gigachat_stream_buffered() {
    let entry = regional_entry("GigaChat-2", "https://host", built_runtime());
    let OperationRequest::Stream(mut streamed) = chat_request(STREAM_CHAT, true) else {
        panic!("a stream operation");
    };
    streamed.request.passthrough.insert(
        String::from(TEXT_COMPLETION_STREAM_ABSENT),
        serde_json::Value::Bool(true),
    );
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(&OperationRequest::Stream(streamed), &entry, &catalog())
        .expect("the prepared marked stream");
    let PreparedRequest::Regional(regional) = &prepared else {
        panic!("a regional prepared request");
    };
    assert!(regional.stream);
}

#[test]
fn minimax_chat_keeps_the_key_over_extra_headers() {
    let entry = regional_entry("MiniMax-M2", "https://host", built_runtime());
    let request = chat_request(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","Authorization":"Bearer caller","content-type":"text/plain"}}"#,
        false,
    );
    let prepared = Provider::Regional(Regional::Minimax)
        .prepare(&request, &entry, &catalog())
        .expect("the prepared MiniMax call");
    let Call::Minimax(chat) = prepared_call(&prepared) else {
        panic!("a MiniMax call");
    };
    assert_eq!(chat.http.headers.get("x-body").unwrap(), "one");
    assert_eq!(chat.http.headers.get("x-shared").unwrap(), "extra");
    assert_eq!(chat.http.headers.get("x-extra").unwrap(), "two");
    assert_eq!(chat.http.headers.get("content-type").unwrap(), "text/plain");
    assert_eq!(
        chat.http.headers.get("authorization").unwrap(),
        "Bearer route-key",
        "the config sets its key over the caller's map"
    );
    let body = sent_body(chat);
    assert!(!body.contains("\"headers\""), "{body}");
    assert!(!body.contains("\"extra_headers\""), "{body}");
}

const COMPATIBLE_HEADERS_CHAT: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two","Authorization":"Bearer caller","content-type":"text/plain"}}"#;

#[test]
fn dashscope_chat_sends_the_supplied_headers_and_keeps_the_caller_authorization() {
    let entry = regional_entry("qwen-plus", "https://host", built_runtime());
    let prepared = Provider::Regional(Regional::Dashscope)
        .prepare(
            &chat_request(COMPATIBLE_HEADERS_CHAT, false),
            &entry,
            &catalog(),
        )
        .expect("the prepared DashScope call");
    let Call::Compatible(wrapper) = prepared_call(&prepared) else {
        panic!("a compatible call");
    };
    let headers = &wrapper.chat.http.headers;
    assert_eq!(headers.get("x-body").unwrap(), "one");
    assert_eq!(headers.get("x-shared").unwrap(), "extra");
    assert_eq!(headers.get("x-extra").unwrap(), "two");
    let content_types: Vec<&str> = headers
        .get_all("content-type")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    assert_eq!(content_types, ["application/json", "text/plain"]);
    assert_eq!(
        headers.get("authorization").unwrap(),
        "Bearer caller",
        "the SDK path merges the caller's headers over the default bearer"
    );
    let body = sent_body(&wrapper.chat);
    assert!(!body.contains("\"headers\""), "{body}");
    assert!(!body.contains("\"extra_headers\""), "{body}");
}

#[test]
fn dashscope_url_userinfo_authorization_is_applied_after_caller_headers() {
    let mut entry = regional_entry("qwen-plus", "https://user:password@host", built_runtime());
    entry.authorization = Some(SecretString::from("Basic dXNlcjpwYXNzd29yZA=="));
    let prepared = Provider::Regional(Regional::Dashscope)
        .prepare(
            &chat_request(COMPATIBLE_HEADERS_CHAT, false),
            &entry,
            &catalog(),
        )
        .expect("the prepared DashScope call");
    let Call::Compatible(wrapper) = prepared_call(&prepared) else {
        panic!("a compatible call");
    };
    let authorization = wrapper.chat.http.headers.get("authorization").unwrap();
    assert_eq!(authorization, "Basic dXNlcjpwYXNzd29yZA==");
    assert!(authorization.is_sensitive());
}

#[test]
fn dashscope_chat_keeps_the_route_key_over_the_caller_in_the_base_handler() {
    let mut entry = regional_entry("qwen-plus", "https://host", built_runtime());
    Arc::get_mut(entry.regional.as_mut().unwrap())
        .unwrap()
        .hosted
        .experimental_handler = true;
    let prepared = Provider::Regional(Regional::Dashscope)
        .prepare(
            &chat_request(COMPATIBLE_HEADERS_CHAT, false),
            &entry,
            &catalog(),
        )
        .expect("the prepared DashScope call");
    let Call::Compatible(wrapper) = prepared_call(&prepared) else {
        panic!("a compatible call");
    };
    let headers = &wrapper.chat.http.headers;
    assert_eq!(headers.get("x-body").unwrap(), "one");
    assert_eq!(
        headers.get("authorization").unwrap(),
        "Bearer route-key",
        "the base handler writes its key over the caller's map"
    );
    assert_eq!(headers.get("content-type").unwrap(), "text/plain");
    let body = sent_body(&wrapper.chat);
    assert!(!body.contains("\"headers\""), "{body}");
    assert!(!body.contains("\"extra_headers\""), "{body}");
}
