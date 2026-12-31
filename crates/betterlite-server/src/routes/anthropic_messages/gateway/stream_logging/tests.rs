#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_native_execute::entry::MessagesExecuteStream as _;
use betterlite_core::api::messages_stream_logging::Logged;
use betterlite_http::error::HttpError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall, UpstreamRequest};
use betterlite_logging::worker::Admission;
use betterlite_models::decisions::Json;
use chrono::Utc;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use tokio::time::sleep;
use url::Url;

use super::super::GatewayMessagesDispatch;
use super::super::port::NativeRequest;
use super::super::port::stream::HostSseStream;
use super::StreamLog;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::tests::support::{
    CALL_ID, DispatchReply, Harness, harness, hidden, logging_state, message_body, messages_body,
    request, send,
};
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::passthrough_runtime::PassThroughRuntime;
use crate::state::ServerState;

const MODEL: &str = "claude-haiku-4-5-20251001";
const HEAD: &str = concat!(
    "event: message_start\n",
    r#"data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-haiku-4-5-20251001","content":[],"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1}}}"#,
    "\n\nevent: content_block_start\n",
    r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    "\n\nevent: content_block_delta\n",
    r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello world"}}"#,
    "\n\nevent: content_block_stop\n",
    r#"data: {"type":"content_block_stop","index":0}"#,
    "\n\n",
);
const TAIL: &str = concat!(
    "event: message_delta\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
    "\n\nevent: message_stop\n",
    r#"data: {"type":"message_stop"}"#,
    "\n\n",
);
const UNREAD: &str = "event: ping\ndata: {\"type\":\"ping\",\"note\":\"never-read\"}\n\n";

#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<(Arc<LoggerEvent>, Arc<SuccessCall>)>>,
}

impl Recorder {
    fn count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn only_call(&self) -> (Arc<LoggerEvent>, Arc<SuccessCall>) {
        let mut calls = self.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        calls.pop().unwrap()
    }
}

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "stream_recorder"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.calls.lock().unwrap().push((event, call));
        Ok(())
    }
}

fn fixture() -> Harness {
    harness(DispatchReply::Message {
        body: message_body(MODEL),
        hidden: hidden(),
    })
}

// the recorder is installed before the runtime is built, so the runtime's success handler reaches it
fn logged(server: &Arc<ServerState>) -> (Arc<PassThroughRuntime>, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    record_successes(server, &recorder);
    (shared_runtime(server).unwrap(), recorder)
}

fn gateway(server: &ServerState) -> GatewayMessagesDispatch {
    GatewayMessagesDispatch::new(
        server,
        Arc::from(Vec::new()),
        Arc::new(|| Utc::now().fixed_offset()),
    )
}

fn native_request(server: &Arc<ServerState>, model: &str) -> NativeRequest {
    let mut state = logging_state();
    state.upstream_request = Some(UpstreamRequest {
        url: Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
        headers: HeaderMap::new(),
        body: format!("{{\"model\":\"{model}\",\"max_tokens\":16}}").into_bytes(),
    });
    NativeRequest {
        host: gateway(server).parts.host.clone().unwrap(),
        logging: Some(Arc::new(Mutex::new(state))),
        shared: Arc::downgrade(&server.shared),
    }
}

fn upstream(
    reads: Vec<Result<Vec<u8>, HttpError>>,
) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    stream::iter(reads).boxed()
}

fn read(text: &str) -> Result<Vec<u8>, HttpError> {
    Ok(text.as_bytes().to_vec())
}

fn logged_response(call: &SuccessCall) -> JsonValue {
    serde_json::to_value(&call.response).unwrap()
}

#[tokio::test]
async fn stream_logging_a_native_stream_logs_success_once_on_the_request_state() {
    let body = format!("{HEAD}{TAIL}");
    let provider = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let mut fixture = fixture();
    let server = Arc::clone(&fixture.server);
    let (runtime, recorder) = logged(&server);
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    Arc::get_mut(&mut services.pipeline).unwrap().calls.dispatch = Arc::new(gateway(&server));
    let mut data = messages_body(Some(true));
    let routed = format!("anthropic/{MODEL}");
    data.insert("model".to_owned(), JsonValue::String(routed));
    let base = format!("http://{}", provider.address);
    data.insert("api_base".to_owned(), JsonValue::String(base));
    let key = "sk-provider".to_owned();
    data.insert("api_key".to_owned(), JsonValue::String(key));
    let incoming = request(Method::POST, MESSAGES_PATH, Some(&data), true);
    let answer = send(&fixture.router(), incoming).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    assert!(answer.text().contains("hello world"));
    provider.finish().unwrap();
    runtime.messages_worker.flush().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.payload.prompt_tokens, 10);
    assert_eq!(event.payload.completion_tokens, 5);
    let response = logged_response(&call);
    assert_eq!(response["choices"][0]["message"]["content"], "hello world");
    assert_eq!(response["id"], "msg_1");
}

#[tokio::test]
async fn stream_logging_a_client_drop_after_two_chunks_bills_them_once() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let mut body = HostSseStream {
        inner: upstream(vec![read(HEAD), read(TAIL), read(UNREAD)]),
        log: StreamLog::start(&native),
    };
    assert_eq!(
        body.next_chunk().await.unwrap(),
        Some(HEAD.as_bytes().to_vec())
    );
    assert_eq!(
        body.next_chunk().await.unwrap(),
        Some(TAIL.as_bytes().to_vec())
    );
    drop(body);
    runtime.messages_worker.flush().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.payload.completion_tokens, 5);
    let response = logged_response(&call);
    assert_eq!(response["choices"][0]["message"]["content"], "hello world");
    assert!(!response.to_string().contains("never-read"));
}

#[tokio::test]
async fn stream_logging_a_finished_stream_is_not_billed_again_when_dropped() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let whole = format!("{HEAD}{TAIL}");
    let mut body = HostSseStream {
        inner: upstream(vec![read(&whole)]),
        log: StreamLog::start(&native),
    };
    assert_eq!(body.next_chunk().await.unwrap(), Some(whole.into_bytes()));
    assert_eq!(body.next_chunk().await.unwrap(), None);
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    drop(body);
    runtime.messages_worker.flush().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    assert_eq!(recorder.count(), 1);
}

#[tokio::test]
async fn stream_logging_an_upstream_error_mid_stream_logs_nothing() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let mut body = HostSseStream {
        inner: upstream(vec![read(HEAD), Err(HttpError::Timeout)]),
        log: StreamLog::start(&native),
    };
    assert_eq!(
        body.next_chunk().await.unwrap(),
        Some(HEAD.as_bytes().to_vec())
    );
    assert!(body.next_chunk().await.is_err());
    drop(body);
    runtime.messages_worker.flush().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    assert_eq!(recorder.count(), 0);
    let state = native.logging.as_ref().unwrap().lock().unwrap();
    assert_eq!(state.litellm_call_id, CALL_ID);
}

#[tokio::test]
async fn stream_logging_the_seams_answer_the_anthropic_endpoint_with_the_messages_route() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let requested = "claude-sonnet-4-5-20250929";
    let native = native_request(&fixture.server, requested);
    let mut log = StreamLog::start(&native).unwrap();
    log.collect(format!("{HEAD}{TAIL}").as_bytes());
    let first = log.seams.first_chunk.lock().unwrap().unwrap();
    sleep(Duration::from_millis(5)).await;
    let routed = log.logging.handle_streaming_logging(log.chunks, false);
    assert_eq!(routed, Ok(Logged::Enqueued(Admission::Accepted)));
    runtime.messages_worker.flush().await;
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(
        call.call_details.get("prompt_cache_response_complete"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        call.call_details.get("completion_start_time"),
        Some(&Json::Text(first.to_rfc3339()))
    );
    assert_eq!(logged_response(&call)["model"], requested);
    let swapped = native.logging.as_ref().unwrap().lock().unwrap();
    assert_eq!(swapped.litellm_call_id, "messages-host");
}

#[tokio::test]
async fn stream_logging_a_sent_body_that_is_no_json_object_logs_the_streamed_model() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, "claude-sonnet-4-5-20250929");
    let sent = native.logging.as_ref().unwrap();
    sent.lock().unwrap().upstream_request.as_mut().unwrap().body = b"not json".to_vec();
    let mut log = StreamLog::start(&native).unwrap();
    log.collect(format!("{HEAD}{TAIL}").as_bytes());
    let routed = log.logging.handle_streaming_logging(log.chunks, false);
    assert_eq!(routed, Ok(Logged::Enqueued(Admission::Accepted)));
    runtime.messages_worker.flush().await;
    let (_event, call) = recorder.only_call();
    assert_eq!(logged_response(&call)["model"], MODEL);
}

#[tokio::test]
async fn stream_logging_a_stream_that_ends_without_chunks_runs_its_log_once() {
    let fixture = fixture();
    let (runtime, _recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let mut body = HostSseStream {
        inner: upstream(Vec::new()),
        log: StreamLog::start(&native),
    };
    assert_eq!(body.next_chunk().await.unwrap(), None);
    drop(body);
    runtime.messages_worker.flush().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let swapped = native.logging.as_ref().unwrap().lock().unwrap();
    assert_eq!(swapped.litellm_call_id, "messages-host");
}

#[tokio::test]
async fn stream_logging_a_server_without_the_runtime_logs_nothing() {
    let fixture = fixture();
    let native = native_request(&fixture.server, MODEL);
    assert!(fixture.server.shared.pass_through_logging.get().is_none());
    assert!(StreamLog::start(&native).is_none());
    let unlogged = NativeRequest {
        logging: None,
        ..native_request(&fixture.server, MODEL)
    };
    drop(shared_runtime(&fixture.server).unwrap());
    assert!(StreamLog::start(&unlogged).is_none());
    assert!(StreamLog::start(&native).is_some());
}
