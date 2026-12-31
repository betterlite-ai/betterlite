#![cfg(test)]

use std::ptr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{HeaderMap, Method, StatusCode};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    MessagesNativeCallInput, MessagesNativeCallResult,
};
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream as _,
};
use betterlite_core::api::messages_sse_events::stream::MessagesProviderStream as _;
use betterlite_core::api::messages_stream_logging::Logged;
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall, UpstreamRequest};
use betterlite_logging::fields::timestamps::{Moment, timestamp_seconds};
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::passthrough_stream_logging::types::{
    CollectedChunksCall, CollectedChunksHandler, EndpointType, HandlerError, HandlerOutcome,
    ProviderChunkHandlers,
};
use betterlite_logging::worker::Admission;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::call_ports::MessagesDispatcher as _;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, GenericStream};
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use betterlite_sdk::router_generic::ports::{
    ActiveStream, MessagesCall, MessagesCallAnswer, MessagesLog,
};
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::task::JoinSet;
use url::Url;

use super::super::port::NativeRequest;
use super::super::port::stream::HostSseStream;
use super::super::{GatewayMessagesDispatch, GatewayRouterMessages};
use super::{StreamLog, replay::from_events};
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::tests::support::{
    CALL_ID, DispatchReply, Harness, config, harness, hidden, logging_state, message_body,
    messages_body, request, send,
};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::proxy_seam;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::cache_settings_update::manager::CacheParams;
use crate::passthrough_runtime::tests::base;
use crate::passthrough_runtime::{PassThroughRuntime, RuntimeInputs};
use crate::routes::anthropic_messages::messages_routing;
use crate::routes::tests::state_for;
use crate::state::ServerState;

mod refusal;

const MODEL: &str = "claude-haiku-4-5-20251001";
const OVERLOADED: &str = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"busy\"}}\n\n";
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
    state.stream = Some(true);
    state
        .model_call_details
        .insert("stream".to_owned(), Json::Bool(true));
    state.upstream_request = Some(UpstreamRequest {
        url: Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
        headers: HeaderMap::new(),
        body: format!("{{\"model\":\"{model}\",\"max_tokens\":16}}").into_bytes(),
    });
    // stream::answer records the stream's head with no body, as production does
    state.httpx_response = Some(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    });
    NativeRequest {
        host: gateway(server).parts.host.clone().unwrap(),
        logging: Some(Arc::new(Mutex::new(state))),
        superseded: Arc::default(),
        shared: Arc::downgrade(&server.shared),
    }
}

fn logged_response(call: &SuccessCall) -> JsonValue {
    serde_json::to_value(&call.response).unwrap()
}

fn stream_reply(body: &str) -> Vec<u8> {
    reply("200 OK", &[("content-type", "text/event-stream")], body)
}

async fn last_request(provider: Serving<Vec<Request>>) -> Request {
    let mut finishing = JoinSet::new();
    finishing.spawn_blocking(move || provider.finish());
    let mut requests = finishing.join_next().await.unwrap().unwrap().unwrap();
    requests.pop().unwrap()
}

async fn assert_native_success(
    fixture: &Harness,
    server: &Arc<ServerState>,
    data: &JsonMap,
    provider: Serving<Vec<Request>>,
) {
    let (runtime, recorder) = logged(server);
    let incoming = request(Method::POST, MESSAGES_PATH, Some(data), true);
    let answer = send(&fixture.router(), incoming).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    assert!(answer.text().contains("hello world"), "{}", answer.text());
    let url = format!("http://{}/v1/messages", provider.address);
    let sent = last_request(provider).await;
    assert_eq!(sent.line, "POST /v1/messages HTTP/1.1");
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.payload.prompt_tokens, 10);
    assert_eq!(event.payload.completion_tokens, 5);
    let pair = call.upstream.as_ref().unwrap();
    assert_eq!(pair.request.url.as_str(), url);
    assert_eq!(pair.request.body, sent.body.as_bytes());
    assert_eq!(pair.status_code, 200);
    assert!(call.call_details.contains_key("first_api_call_start_time"));
    let response = logged_response(&call);
    assert_eq!(response["choices"][0]["message"]["content"], "hello world");
    assert_eq!(response["id"], "msg_1");
}

#[tokio::test]
async fn stream_logging_a_native_stream_logs_success_once_on_the_request_state() {
    let provider = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let mut fixture = fixture();
    let server = &fixture.server;
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    Arc::get_mut(&mut services.pipeline).unwrap().calls.dispatch = Arc::new(gateway(server));
    let mut data = messages_body(Some(true));
    let routed = format!("anthropic/{MODEL}");
    data.insert("model".to_owned(), JsonValue::String(routed));
    let base = format!("http://{}", provider.address);
    data.insert("api_base".to_owned(), JsonValue::String(base));
    let key = "sk-provider".to_owned();
    data.insert("api_key".to_owned(), JsonValue::String(key));
    assert_native_success(&fixture, server, &data, provider).await;
}

fn routed_server(fixture: &mut Harness, yaml: &str) -> Arc<ServerState> {
    let loaded = config(yaml);
    let server = state_for(&loaded);
    assert!(
        server
            .shared
            .router
            .install_from_config(&loaded, false, RouterConstruction::default())
            .unwrap()
    );
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    let calls = &mut Arc::get_mut(&mut services.pipeline).unwrap().calls;
    calls.routing = Some(messages_routing(&server).unwrap());
    server
}

fn deployment(group: &str, model: &str, provider: &Serving<Vec<Request>>) -> String {
    format!(
        "  - model_name: {group}\n    model_info: {{id: {group}-one}}\n    litellm_params:\n      model: anthropic/{model}\n      api_base: http://{}\n      api_key: sk-provider\n",
        provider.address
    )
}

#[tokio::test]
async fn stream_logging_a_routed_stream_keeps_the_request_state() {
    let provider = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let mut fixture = fixture();
    let row = deployment("messages-test", MODEL, &provider);
    let server = routed_server(&mut fixture, &format!("model_list:\n{row}"));
    assert_native_success(&fixture, &server, &messages_body(Some(true)), provider).await;
}

fn attempt_log() -> MessagesLog {
    let mut state = logging_state();
    state.stream = Some(true);
    state
        .model_call_details
        .insert("stream".to_owned(), Json::Bool(true));
    MessagesLog {
        logging: LoggingHandle {
            state: Arc::new(Mutex::new(state)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        },
        superseded: Arc::default(),
    }
}

struct UnloggedCall;

#[async_trait]
impl MessagesCall for UnloggedCall {
    async fn call(
        &self,
        _input: MessagesNativeCallInput,
    ) -> Result<MessagesCallAnswer, GenericError> {
        panic!("a port that cannot bind logging must reject the attempt before sending");
    }
}

#[tokio::test]
async fn stream_logging_rejects_an_unsupported_or_repeated_binding() {
    let failure = UnloggedCall.bind_logging(attempt_log()).err().unwrap();
    assert_eq!(
        failure.to_string(),
        "the messages call does not support request logging"
    );
    let server = fixture().server;
    let seam = proxy_seam(&server).unwrap();
    let gateway = GatewayRouterMessages::new(&server, &seam).unwrap();
    let bound = gateway.bind_logging(attempt_log()).unwrap();
    let repeated = bound.bind_logging(attempt_log()).err().unwrap();
    assert_eq!(
        repeated.message,
        "the messages dispatcher does not support request logging"
    );
}

#[tokio::test]
async fn stream_logging_dispatcher_uses_its_bound_state_without_a_cache_wrapper() {
    let wire = format!("{HEAD}{TAIL}");
    let provider = serve_each(vec![stream_reply(&wire)]).unwrap();
    let server = fixture().server;
    let (runtime, recorder) = logged(&server);
    let seam = proxy_seam(&server).unwrap();
    let gateway = GatewayRouterMessages::new(&server, &seam).unwrap();
    let dispatcher = gateway.bind_logging(attempt_log()).unwrap();
    let mut input: MessagesDispatchInput = serde_json::from_str(&format!(
        r#"{{"request":{{"model":"anthropic/{MODEL}","messages":[{{"role":"user","content":"hi"}}],"max_tokens":16,"stream":true,"api_base":"http://{}"}}}}"#,
        provider.address
    )).unwrap();
    input.request.as_mut().unwrap().api_key = Some(SecretString::from("sk-provider"));
    let outcome = dispatcher.dispatch(input).await.unwrap();
    let MessagesNativeCallResult::Native(entry) = outcome.result else {
        panic!("expected a native answer");
    };
    let MessagesEntryResult::Stream(mut body) = *entry else {
        panic!("expected a provider stream");
    };
    let mut received = Vec::new();
    while let Some(chunk) = body.next_chunk().await.unwrap() {
        received.extend(chunk);
    }
    assert_eq!(received, wire.as_bytes());
    runtime.stop_workers().await;
    let (event, _) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    let sent = last_request(provider).await;
    assert!(!sent.body.contains(CALL_ID));
    assert!(!sent.body.contains("superseded"));
}

#[tokio::test]
async fn stream_logging_binding_preserves_chat_dispatch_and_redaction() {
    let chat = r#"{"id":"chatcmpl-live","object":"chat.completion","created":1730000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"bridge answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
    let response = reply("200 OK", &[("content-type", "application/json")], chat);
    let provider = serve_each(vec![response]).unwrap();
    let mut fixture = fixture();
    let yaml = format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://{}/v1\n      api_key: sk-provider\n",
        provider.address
    );
    let server = routed_server(&mut fixture, &yaml);
    let seam = proxy_seam(&server).unwrap();
    let gateway = GatewayRouterMessages::new(&server, &seam).unwrap();
    let dispatcher = gateway.bind_logging(attempt_log()).unwrap();
    assert!(ptr::eq(dispatcher.redactor(), gateway.redactor()));
    let input = serde_json::from_str(
        r#"{"request":{"model":"openai/gpt-4o-mini","max_tokens":24,"messages":[{"role":"user","content":"question"}]}}"#,
    ).unwrap();
    let outcome = dispatcher.dispatch(input).await.unwrap();
    let MessagesNativeCallResult::Chat(call) = outcome.result else {
        panic!("expected a chat bridge call");
    };
    let answer = dispatcher.chat(*call).await.unwrap();
    let MessagesEntryResult::Response(body) = answer.answer else {
        panic!("expected a bridged message");
    };
    assert!(
        serde_json::to_string(&body)
            .unwrap()
            .contains("bridge answer")
    );
    assert!(
        last_request(provider)
            .await
            .line
            .contains("/chat/completions")
    );
}

fn fallback_config(first: &Serving<Vec<Request>>, second: &Serving<Vec<Request>>) -> String {
    let primary = deployment("messages-test", "claude-sonnet-4-20250514", first);
    let backup = deployment("backup", MODEL, second);
    format!(
        "model_list:\n{primary}{backup}router_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  fallbacks: [{{messages-test: [backup]}}]\n"
    )
}

#[tokio::test]
async fn stream_logging_a_streaming_fallback_bills_only_the_adopted_source() {
    let first = stream_reply(OVERLOADED);
    let provider = serve_each(vec![first, stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let mut fixture = fixture();
    let yaml = fallback_config(&provider, &provider);
    let server = routed_server(&mut fixture, &yaml);
    assert_native_success(&fixture, &server, &messages_body(Some(true)), provider).await;
}

async fn routed_stream(
    server: &Arc<ServerState>,
    group: &str,
    logging: Option<LoggingHandle>,
) -> Box<dyn GenericStream> {
    let mut data = messages_body(Some(true));
    data.insert("model".to_owned(), JsonValue::String(group.to_owned()));
    let request = GenericRequest {
        call_type: ANTHROPIC_MESSAGES.to_owned(),
        args: converted(data).unwrap(),
        logging,
        caller: None,
    };
    let router = router_calls(server).unwrap().generic;
    let outcome = router.generic_call(request).await.unwrap();
    let GenericOutcome::Stream(body) = outcome else {
        panic!("expected a routed stream");
    };
    body
}

async fn read_routed_stream(mut body: Box<dyn GenericStream>) -> String {
    let mut received = Vec::new();
    while let Some(chunk) = body.next_chunk().await.unwrap() {
        received.extend(chunk);
    }
    assert_eq!(body.next_chunk().await.unwrap(), None);
    body.close().await;
    String::from_utf8(received).unwrap()
}

fn cached_server(yaml: &str) -> Arc<ServerState> {
    let loaded = config(yaml);
    let server = state_for(&loaded);
    let construction = RouterConstruction::default();
    assert!(
        server
            .shared
            .router
            .install_from_config(&loaded, true, construction)
            .unwrap()
    );
    open_local_cache(&server);
    server
}

fn open_local_cache(server: &ServerState) {
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    let opened = server
        .shared
        .cache_reinit
        .init_cache_usage(&params)
        .unwrap();
    assert!(opened.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_logging_no_store_releases_the_cache_before_stream_end() {
    let provider = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let row = deployment("messages-test", MODEL, &provider);
    let server = cached_server(&format!("model_list:\n{row}"));
    let (runtime, recorder) = logged(&server);
    let cache = server.shared.response_cache.get().unwrap();
    let previous = Arc::downgrade(&cache);
    drop(cache);
    let mut data = messages_body(Some(true));
    let control = serde_json::from_str(r#"{"no-store":true}"#).unwrap();
    data.insert("cache".to_owned(), control);
    let request = GenericRequest {
        call_type: ANTHROPIC_MESSAGES.to_owned(),
        args: converted(data).unwrap(),
        logging: Some(attempt_log().logging),
        caller: None,
    };
    let router = router_calls(&server).unwrap().generic;
    let GenericOutcome::Stream(body) = router.generic_call(request).await.unwrap() else {
        panic!("expected the live provider stream");
    };
    // A writer would keep the old cache alive until it could persist the completed stream.
    open_local_cache(&server);
    assert!(previous.upgrade().is_none());
    assert!(read_routed_stream(body).await.contains("hello world"));
    assert!(last_request(provider).await.body.contains(MODEL));
    runtime.stop_workers().await;
    let (event, _) = recorder.only_call();
    assert_eq!(event.payload.cache_hit, Some(false));
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_logging_cached_fallback_submits_no_job_for_the_failed_primary() {
    let primary = serve_each(vec![stream_reply(OVERLOADED)]).unwrap();
    let backup = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let server = cached_server(&fallback_config(&primary, &backup));
    let (runtime, recorder) = logged(&server);
    // Warm the fallback without a log, then take its provider offline so only a replay can answer.
    let warm = read_routed_stream(routed_stream(&server, "backup", None).await).await;
    assert!(warm.contains("hello world"), "{warm}");
    server.shared.cache_writes.wait_idle().await;
    assert!(last_request(backup).await.body.contains(MODEL));
    assert_eq!(runtime.messages_worker.stats().accepted, 0);

    let handle = attempt_log().logging;
    let state = Arc::clone(&handle.state);
    let mut body = routed_stream(&server, "messages-test", Some(handle)).await;
    let frame = String::from_utf8(body.next_chunk().await.unwrap().unwrap()).unwrap();
    assert!(frame.contains("message_start"), "{frame}");
    let first = state.lock().unwrap().completion_start_time.unwrap();
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    let replay = format!("{frame}{}", read_routed_stream(body).await);
    assert!(
        last_request(primary)
            .await
            .body
            .contains("claude-sonnet-4-20250514")
    );
    assert!(replay.contains("hello world"), "{replay}");
    assert!(!replay.contains("overloaded_error"), "{replay}");
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    assert_cached_success(&recorder, Some(first));
}

fn assert_cached_success(recorder: &Recorder, first: Option<DateTime<FixedOffset>>) {
    let (event, call) = recorder.only_call();
    if let Some(time) = first {
        assert_eq!(
            call.call_details.get("completion_start_time"),
            Some(&Json::Text(time.to_rfc3339()))
        );
        let stamp = timestamp_seconds(&Moment::DateTime(time));
        assert_eq!(event.payload.completion_start_time, stamp);
        assert!(stamp <= event.payload.start_time);
        assert_eq!(
            event.payload.response_time,
            stamp.checked_sub(event.payload.start_time).unwrap()
        );
    } else {
        assert_eq!(event.payload.completion_start_time, event.payload.end_time);
    }
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.payload.cache_hit, Some(true));
    assert_eq!(event.payload.response_cost, Decimal::ZERO);
    assert_eq!(event.payload.prompt_tokens, 10);
    assert_eq!(event.payload.completion_tokens, 5);
    assert!(call.upstream.is_none());
    assert_eq!(call.call_details.get("cache_hit"), Some(&Json::Bool(true)));
    let Some(Json::Object(details)) = call.call_details.get(CACHING_DETAILS) else {
        panic!("the replay did not carry cache timing");
    };
    assert_eq!(details.get("cache_hit"), Some(&Json::Bool(true)));
    let response = logged_response(&call);
    assert_eq!(response["id"], "msg_1");
    assert_eq!(response["model"], format!("anthropic/{MODEL}"));
    assert_eq!(response["choices"][0]["message"]["content"], "hello world");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_logging_cache_hit_waits_for_eof_and_bills_only_once() {
    let provider = serve_each(vec![stream_reply(&format!("{HEAD}{TAIL}"))]).unwrap();
    let row = deployment("messages-test", MODEL, &provider);
    let server = cached_server(&format!("model_list:\n{row}"));
    let (runtime, recorder) = logged(&server);
    let warm = routed_stream(&server, "messages-test", None).await;
    assert!(read_routed_stream(warm).await.contains("hello world"));
    server.shared.cache_writes.wait_idle().await;
    assert!(last_request(provider).await.body.contains(MODEL));
    let unlogged = routed_stream(&server, "messages-test", None).await;
    assert!(read_routed_stream(unlogged).await.contains("message_stop"));
    let mut abandoned = routed_stream(&server, "messages-test", Some(attempt_log().logging)).await;
    assert!(abandoned.next_chunk().await.unwrap().is_some());
    abandoned.close().await;
    drop(abandoned);
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    let handle = attempt_log().logging;
    let state = Arc::clone(&handle.state);
    let mut replay = routed_stream(&server, "messages-test", Some(handle)).await;
    assert!(replay.hidden_params().contains_key("cache_key"));
    assert_eq!(
        replay.hidden_params().get("cache_hit"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        state.lock().unwrap().model_call_details.get("cache_hit"),
        Some(&Json::Bool(true))
    );
    assert!(replay.next_chunk().await.unwrap().is_some());
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    assert!(read_routed_stream(replay).await.contains("message_stop"));
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    assert_cached_success(&recorder, None);
}

#[tokio::test]
async fn stream_logging_a_superseded_stream_cannot_bill_on_late_eof() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let primary = native_request(&fixture.server, MODEL);
    let active = ActiveStream::default();
    active.supersede(Some(&primary.superseded));
    let mut body = HostSseStream {
        inner: stream::iter([Ok(OVERLOADED.as_bytes().to_vec())]).boxed(),
        log: StreamLog::start(&primary),
    };
    assert_eq!(
        body.next_chunk().await.unwrap(),
        Some(OVERLOADED.as_bytes().to_vec())
    );
    let next = Arc::default();
    active.supersede(Some(&next));
    assert_eq!(body.next_chunk().await.unwrap(), None);
    drop(body);
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    assert_eq!(recorder.count(), 0);
    assert_eq!(
        primary.logging.unwrap().lock().unwrap().litellm_call_id,
        CALL_ID
    );
}

#[tokio::test]
async fn stream_logging_a_client_drop_after_two_chunks_bills_them_once() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let (start, delta) = HEAD.as_bytes().split_at(32);
    let reads = [
        Ok(start.to_vec()),
        Ok(delta.to_vec()),
        Ok(TAIL.as_bytes().to_vec()),
    ];
    let mut body = HostSseStream {
        inner: stream::iter(reads).boxed(),
        log: StreamLog::start(&native),
    };
    assert_eq!(body.next_chunk().await.unwrap(), Some(start.to_vec()));
    assert_eq!(body.next_chunk().await.unwrap(), Some(delta.to_vec()));
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    let tracker = &fixture.server.shared.http.tracker;
    let previous = tracker.len();
    drop(body);
    assert_eq!(tracker.len(), previous.saturating_add(1));
    runtime.messages_worker.flush().await;
    assert_eq!(tracker.len(), previous);
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let (event, call) = recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert_eq!(event.payload.prompt_tokens, 10);
    assert!(event.payload.completion_tokens > 0);
    let response = logged_response(&call);
    assert_eq!(response["choices"][0]["message"]["content"], "hello world");
    assert_eq!(
        call.call_details.get("prompt_cache_response_complete"),
        Some(&Json::Bool(false))
    );
}

#[tokio::test]
async fn stream_logging_a_finished_stream_is_not_billed_again_when_dropped() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let whole = format!("{HEAD}{TAIL}");
    let mut body = HostSseStream {
        inner: stream::iter([Ok(whole.as_bytes().to_vec())]).boxed(),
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
        inner: stream::iter([Ok(HEAD.as_bytes().to_vec()), Err(HttpError::Timeout)]).boxed(),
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

const STARTED: &str = "2025-03-01T10:00:00+00:00";
const FIRST_CHUNK: &str = "2025-03-01T10:00:02+00:00";
const FINISHED: &str = "2025-03-01T10:00:07+00:00";

// what the anthropic handler was handed, with the first-chunk time the swapped state carries
struct Handed {
    endpoint: EndpointType,
    route: String,
    start: DateTime<FixedOffset>,
    end: DateTime<FixedOffset>,
    first_chunk: Option<DateTime<FixedOffset>>,
    body: Option<Json>,
    lines: Vec<String>,
}

#[derive(Default)]
struct RouteProbe(Mutex<Vec<Handed>>);

impl CollectedChunksHandler for RouteProbe {
    fn handle(&self, call: &CollectedChunksCall<'_>) -> Result<HandlerOutcome, HandlerError> {
        let first_chunk = call
            .logging_obj
            .read(&mut |state| state.completion_start_time)
            .flatten();
        self.0.lock().unwrap().push(Handed {
            endpoint: call.endpoint_type,
            route: call.url_route.to_owned(),
            start: call.start_time,
            end: call.end_time,
            first_chunk,
            body: call.request_body.cloned(),
            lines: call.lines.to_vec(),
        });
        Ok(HandlerOutcome::default())
    }
}

struct SetClock(Mutex<DateTime<FixedOffset>>);

impl SuccessClock for SetClock {
    fn now(&self) -> DateTime<FixedOffset> {
        *self.0.lock().unwrap()
    }
}

// the server's runtime, with a recording anthropic handler and a clock each test sets
fn probed(server: &ServerState) -> (Arc<RouteProbe>, Arc<SetClock>, Arc<PassThroughRuntime>) {
    let probe = Arc::new(RouteProbe::default());
    let started = DateTime::parse_from_rfc3339(STARTED).unwrap();
    let clock = Arc::new(SetClock(Mutex::new(started)));
    let mut built = PassThroughRuntime::new(RuntimeInputs {
        clock: Arc::<SetClock>::clone(&clock),
        ..base()
    });
    let handlers = &built.chunk_handlers;
    Arc::get_mut(&mut built.streaming.router).unwrap().providers =
        Arc::new(ProviderChunkHandlers {
            anthropic: Arc::<RouteProbe>::clone(&probe),
            vertex: Arc::clone(&handlers.vertex),
            gemini: Arc::clone(&handlers.gemini),
            openai: Arc::clone(&handlers.openai),
        });
    let runtime = server
        .shared
        .pass_through_logging
        .get_or_init(|| Arc::new(built));
    (probe, clock, Arc::clone(runtime))
}

#[tokio::test]
async fn stream_logging_replay_keeps_the_deployment_model_and_speed_without_credentials() {
    let server = fixture().server;
    let (probe, clock, runtime) = probed(&server);
    let request = GenericRequest {
        call_type: ANTHROPIC_MESSAGES.to_owned(),
        args: serde_json::from_str(
            r#"{"model":"anthropic/backup","speed":"fast","api_key":"sk-private"}"#,
        )
        .unwrap(),
        logging: Some(attempt_log().logging),
        caller: None,
    };
    let events = vec![HEAD.to_owned(), TAIL.to_owned()];
    let mut replay = from_events(&server, request, events);
    assert_eq!(
        replay.next_chunk().await.unwrap(),
        Some(HEAD.as_bytes().to_vec())
    );
    assert_eq!(
        replay.next_chunk().await.unwrap(),
        Some(TAIL.as_bytes().to_vec())
    );
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    let finished = DateTime::parse_from_rfc3339(FINISHED).unwrap();
    *clock.0.lock().unwrap() = finished;
    assert_eq!(replay.next_chunk().await.unwrap(), None);
    assert_eq!(replay.next_chunk().await.unwrap(), None);
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let handed = probe.0.lock().unwrap();
    let [only] = handed.as_slice() else {
        panic!("expected exactly one replay log");
    };
    let expected: Json =
        serde_json::from_str(r#"{"model":"anthropic/backup","speed":"fast"}"#).unwrap();
    assert_eq!(only.body.as_ref(), Some(&expected));
    assert_eq!(only.first_chunk, None);
    assert_eq!(only.end, finished);
}

#[rstest]
#[case::primary(false, STARTED, FIRST_CHUNK)]
#[case::live_fallback(true, FIRST_CHUNK, STARTED)]
#[tokio::test]
async fn stream_logging_the_seams_answer_the_anthropic_endpoint_with_the_messages_route(
    #[case] fallback: bool,
    #[case] start: &str,
    #[case] first: &str,
) {
    let fixture = fixture();
    let (probe, clock, runtime) = probed(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let first_chunk = DateTime::parse_from_rfc3339(FIRST_CHUNK).unwrap();
    if fallback {
        let mut primary = StreamLog::start(&native).unwrap();
        primary.collect(OVERLOADED.as_bytes());
        *clock.0.lock().unwrap() = first_chunk;
    }
    let mut log = StreamLog::start(&native).unwrap();
    *clock.0.lock().unwrap() = first_chunk;
    log.collect(HEAD.as_bytes());
    let finished = DateTime::parse_from_rfc3339(FINISHED).unwrap();
    *clock.0.lock().unwrap() = finished;
    log.collect(TAIL.as_bytes());
    let routed = log.logging.handle_streaming_logging(log.chunks, false);
    assert_eq!(routed, Ok(Logged::Enqueued(Admission::Accepted)));
    runtime.stop_workers().await;
    let handed = probe.0.lock().unwrap();
    let [only] = handed.as_slice() else {
        panic!("the handler ran {} times", handed.len());
    };
    assert_eq!(only.endpoint, EndpointType::Anthropic);
    assert_eq!(only.route, MESSAGES_PATH);
    assert_eq!(only.start, DateTime::parse_from_rfc3339(start).unwrap());
    let expected = DateTime::parse_from_rfc3339(first).unwrap();
    assert_eq!(only.first_chunk, Some(expected));
    assert_eq!(only.end, finished);
    assert!(only.lines.iter().any(|line| line == "event: message_stop"));
}

#[tokio::test]
async fn stream_logging_preserves_the_first_chunk_time_and_late_request_writes() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let requested = "claude-sonnet-4-5-20250929";
    let native = native_request(&fixture.server, requested);
    let mut log = StreamLog::start(&native).unwrap();
    log.collect(HEAD.as_bytes());
    let state = native.logging.as_ref().unwrap();
    let first = state.lock().unwrap().completion_start_time.unwrap();
    log.collect(TAIL.as_bytes());
    let routed = log.logging.handle_streaming_logging(log.chunks, false);
    assert_eq!(routed, Ok(Logged::Enqueued(Admission::Accepted)));
    {
        let mut held = state.lock().unwrap();
        assert_eq!(held.litellm_call_id, CALL_ID);
        held.litellm_params.insert(
            "metadata".to_owned(),
            serde_json::from_str(r#"{"marker":"after enqueue"}"#).unwrap(),
        );
    }
    runtime.messages_worker.flush().await;
    let (event, call) = recorder.only_call();
    assert!(event.stream);
    assert_eq!(
        event.litellm_metadata.get("marker"),
        Some(&Json::Text("after enqueue".to_owned()))
    );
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
    let swapped = state.lock().unwrap();
    assert_eq!(swapped.litellm_call_id, "messages-host");
}

#[tokio::test]
async fn stream_logging_a_sent_body_that_is_no_json_object_logs_the_streamed_model() {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, "claude-sonnet-4-5-20250929");
    let sent = native.logging.as_ref().unwrap();
    {
        let mut held = sent.lock().unwrap();
        held.upstream_request.as_mut().unwrap().body = b"not json".to_vec();
        let _fallback = held.model_call_details.shift_remove("model");
    }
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
    let (probe, _clock, runtime) = probed(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let mut body = HostSseStream {
        inner: stream::empty().boxed(),
        log: StreamLog::start(&native),
    };
    assert_eq!(body.next_chunk().await.unwrap(), None);
    drop(body);
    runtime.stop_workers().await;
    assert_eq!(runtime.messages_worker.stats().accepted, 1);
    let handed = probe.0.lock().unwrap();
    let [only] = handed.as_slice() else {
        panic!("the handler ran {} times", handed.len());
    };
    assert!(only.lines.is_empty());
    assert_eq!(only.first_chunk, None);
    let swapped = native.logging.as_ref().unwrap().lock().unwrap();
    assert_eq!(swapped.litellm_call_id, "messages-host");
}

#[rstest]
#[case::byte_limit(HEAD.len(), 3)]
#[case::chunk_limit(HEAD.len().saturating_add(TAIL.len()), 1)]
#[tokio::test]
async fn stream_logging_limits_the_log_copy_and_keeps_forwarding(
    #[case] bytes: usize,
    #[case] chunks: usize,
) {
    let fixture = fixture();
    let (runtime, recorder) = logged(&fixture.server);
    let native = native_request(&fixture.server, MODEL);
    let mut log = StreamLog::start(&native).unwrap();
    let budget = log.budget.as_mut().unwrap();
    let limits = ApiLimits::default();
    assert_eq!(budget.max_bytes, limits.max_json_bytes);
    assert_eq!(budget.max_chunks, limits.max_items);
    budget.max_bytes = bytes;
    budget.max_chunks = chunks;
    let head = HEAD.as_bytes().to_vec();
    let tail = TAIL.as_bytes().to_vec();
    let reads = [Ok(head.clone()), Ok(tail.clone()), Ok(Vec::new())];
    let mut body = HostSseStream {
        inner: stream::iter(reads).boxed(),
        log: Some(log),
    };
    assert_eq!(body.next_chunk().await.unwrap(), Some(head.clone()));
    assert_eq!(body.next_chunk().await.unwrap(), Some(tail));
    assert_eq!(body.next_chunk().await.unwrap(), Some(Vec::new()));
    assert_eq!(body.log.as_ref().unwrap().chunks, [head]);
    assert_eq!(body.next_chunk().await.unwrap(), None);
    runtime.messages_worker.flush().await;
    let (_event, call) = recorder.only_call();
    assert_eq!(
        call.call_details.get("prompt_cache_response_complete"),
        Some(&Json::Bool(false))
    );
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
