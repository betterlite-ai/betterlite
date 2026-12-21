#![cfg(test)]

use std::collections::BTreeMap;
use std::str;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Uri};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_http::error::HttpError;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_redact::secret::Redactor;
use betterlite_server_management::python_hooks::PythonHooks;
use futures_util::StreamExt as _;
use futures_util::stream;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::end_of_stream::StreamEnd;
use super::logging::ChatRequestLogging;
use super::snapshot::ChunkLog;
use super::{
    ProxySlotRelease, StreamCaller, chunk_log, guardrail_headers, hidden_params, stream_caller,
};
use crate::api::request_intake::IntakeCaller;
use crate::app::inference::stream_generator::stream_generator;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::routes::chat::streaming::items::{UpstreamItems, upstream_items};
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::server::shared_state::shared_from_process;
use crate::sse_data_generator::types::{
    CleanupOutcome, FailureParam, FailureType, ItemStream, StreamCleanup, StreamFailure,
    StreamSnapshot as _, StreamSource,
};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::{CleanupError, CleanupFuture, SlotRelease};

pub(super) const FIRST: &str = concat!(
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":null}]}"#,
    "\n\n"
);
pub(super) const LAST: &str = concat!(
    r#"data: {"id":"c2","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[{"index":0,"delta":{"content":"bye"},"finish_reason":"stop"}]}"#,
    "\n\n"
);
pub(super) const DONE: &str = "data: [DONE]\n\n";

pub(super) fn config(upstream: &str, extra: &str) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: sk-test\n      api_base: http://{upstream}/v1\n{extra}"
    )
}

pub(super) async fn booted(yaml: &str) -> (Router, Arc<ServerState>) {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    application(&config, chat, shared, &TaskTracker::new())
        .await
        .unwrap()
}

pub(super) fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

// a streamed acompletion's logging object, as the chat route's B012 state would hold it
pub(super) fn logging_state() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(
        r#"{"model":"gpt-4o-mini","call_type":"acompletion","start_time":"2026-02-01T00:00:00+00:00","litellm_call_id":"call-end","function_id":"function-end","stream":true}"#,
    )
    .unwrap();
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(16).unwrap();
    let next_trace = || "trace-end".to_owned();
    LoggingState::new(init, setup, &redactor, next_trace, || Duration::ZERO).unwrap()
}

// the parked completion post-call guardrails arm, counting its runs
#[derive(Default)]
pub(super) struct Counted(pub(super) Arc<AtomicUsize>);

impl StreamCompletion for Counted {
    fn complete(&self, _args: ParkedArgs) -> StreamWork {
        let runs = Arc::clone(&self.0);
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
        })
    }
}

const USAGE: &str = concat!(
    r#"data: {"id":"c3","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
    "\n\n"
);

enum Tail {
    Immediate,
    OnPing,
}

// reads the request head and its content-length body, then answers with a stream that holds its tail until released
async fn quiet_upstream(listener: TcpListener, release: Option<oneshot::Receiver<()>>) {
    let (mut socket, _) = listener.accept().await.unwrap();
    read_request(&mut socket).await;
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(FIRST.as_bytes()).await.unwrap();
    socket.flush().await.unwrap();
    if let Some(tail_release) = release {
        tail_release.await.unwrap();
    }
    for frame in [LAST, USAGE, DONE] {
        socket.write_all(frame.as_bytes()).await.unwrap();
    }
    socket.shutdown().await.unwrap();
}

// the booted gateway's answer to one streamed chat request, read frame by frame so a ping releases the upstream tail
async fn streamed(extra: &str, body: &'static str, tail: Tail) -> (StatusCode, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (app, _state) = booted(&config(&address, extra)).await;
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let (release_tail, mut release_sender) = match tail {
        Tail::Immediate => (None, None),
        Tail::OnPing => {
            let (sender, receiver) = oneshot::channel();
            (Some(receiver), Some(sender))
        }
    };
    let ((), (status, text)) = tokio::join!(quiet_upstream(listener, release_tail), async move {
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let mut frames = response.into_body().into_data_stream();
        let mut text = String::new();
        while let Some(frame) = frames.next().await {
            let chunk = frame.unwrap();
            text.push_str(str::from_utf8(&chunk).unwrap());
            if text.contains(r#""content":"good""#)
                && text.contains(": ping\n\n")
                && let Some(sender) = release_sender.take()
            {
                sender.send(()).unwrap();
            }
        }
        (status, text)
    });
    (status, text)
}

async fn read_request(socket: &mut TcpStream) {
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n") {
        received.push(socket.read_u8().await.unwrap());
    }
    let head = String::from_utf8(received).unwrap().to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .map_or(0, |value| value.trim().parse().unwrap());
    let mut sent = vec![0_u8; length];
    socket.read_exact(&mut sent).await.unwrap();
}

#[tokio::test]
async fn quiet_upstream_gets_ping() {
    // the router's deployment view only exists after the lifespan, so the global interval drives the ping here
    let extra = "litellm_settings:\n  sse_keepalive_ping_interval_seconds: 1\n";
    let body = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
    let (status, text) = streamed(extra, body, Tail::OnPing).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let first = text.find(r#""content":"good""#).expect("the first chunk");
    let ping = text.find(": ping\n\n").expect("a keepalive ping");
    let last = text.find(r#""content":"bye""#).expect("the last chunk");
    assert!(first < ping && ping < last, "{text}");
    assert!(text.ends_with(DONE), "{text}");
}

#[rstest]
#[case::asked(
    r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#,
    true
)]
#[case::declined(
    r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    false
)]
#[tokio::test]
async fn usage_chunk_follows_client_ask(#[case] body: &'static str, #[case] kept: bool) {
    let (status, text) = streamed("", body, Tail::Immediate).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(text.contains(r#""total_tokens":5"#), kept, "{text}");
    assert_eq!(text.matches(DONE).count(), 1, "{text}");
}

pub(super) struct CountedRelease(pub(super) Arc<AtomicUsize>);

impl SlotRelease<UserAPIKeyAuth> for CountedRelease {
    fn release_on_disconnect<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
    ) -> CleanupFuture<'call, Result<(), CleanupError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

// B8605's cleanup behind a recorder of what the generator handed it
struct SeenCleanup {
    inner: DisconnectCleanup<UserAPIKeyAuth>,
    seen: Arc<Mutex<Vec<(bool, usize)>>>,
}

impl StreamCleanup<UserAPIKeyAuth> for SeenCleanup {
    fn finalize(&self, outcome: CleanupOutcome<UserAPIKeyAuth>) {
        let chunks = outcome
            .response
            .as_ref()
            .map_or(0, |snapshot| snapshot.collected().chunks.len());
        self.seen
            .lock()
            .unwrap()
            .push((outcome.client_disconnected, chunks));
        self.inner.finalize(outcome);
    }
}

fn sse(frames: &[&str]) -> Vec<Result<Vec<u8>, HttpError>> {
    frames
        .iter()
        .map(|frame| Ok(frame.as_bytes().to_vec()))
        .collect()
}

fn items_over(
    state: &ServerState,
    upstream: Vec<Result<Vec<u8>, HttpError>>,
    log: &ChunkLog,
    tracker: &TaskTracker,
) -> ItemStream {
    let source = UpstreamItems {
        upstream: stream::iter(upstream).chain(stream::pending()).boxed(),
        model: "chat".to_owned(),
        include_usage: false,
        executor: Arc::clone(&state.executor),
        hidden: JsonObject::new(),
        end: StreamEnd {
            logging: Arc::new(ChatRequestLogging {
                logged: None,
                tracker: tracker.clone(),
                now: SystemTime::now,
            }),
            log: log.clone(),
            request_data: JsonObject::new(),
            tracker: tracker.clone(),
        },
    };
    upstream_items(source, state.executor.deployments.first().unwrap())
}

#[tokio::test]
async fn dropped_body_cleans_up_once() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let tracker = TaskTracker::new();
    let released = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let cleanup = SeenCleanup {
        inner: DisconnectCleanup {
            logging: Arc::new(ChatRequestLogging {
                logged: None,
                tracker: tracker.clone(),
                now: SystemTime::now,
            }),
            slots: Arc::new(CountedRelease(Arc::clone(&released))),
            tracker: tracker.clone(),
            disable_streaming_logging: true,
        },
        seen: Arc::clone(&seen),
    };
    let log = ChunkLog::default();
    let items = items_over(&state, sse(&[FIRST]), &log, &tracker);
    let generator = stream_generator(&state, Arc::new(cleanup), None).await;
    let mut body = generator.generate(GeneratorInput {
        response: StreamSource {
            items,
            hidden: JsonObject::new(),
            snapshot: Some(Arc::new(log)),
        },
        key: caller(),
        request_data: BTreeMap::new(),
        request: None,
        responses_stream_errors: false,
    });
    let first = body.next().await.unwrap().unwrap();
    let text = String::from_utf8(first.to_vec()).unwrap();
    assert!(text.contains(r#""content":"good""#), "{text}");
    drop(body);
    tracker.close();
    tracker.wait().await;
    assert_eq!(*seen.lock().unwrap(), vec![(true, 1)]);
    assert_eq!(released.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn chunk_log_keeps_chunk_order() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let tracker = TaskTracker::new();
    let deployment = state.executor.deployments.first().unwrap();
    let data: JsonObject =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"hi"}]}"#).unwrap();
    let log = chunk_log(&data, deployment);
    let after_done = sse(&[FIRST, LAST, DONE, FIRST]);
    let items: Vec<_> = items_over(&state, after_done, &log, &tracker)
        .collect()
        .await;
    let bodies: Vec<JsonObject> = items
        .into_iter()
        .map(|item| {
            let Ok(StreamItem::Chunk(chunk)) = item else {
                panic!("not a chunk: {item:?}");
            };
            chunk.body
        })
        .collect();
    let ids: Vec<_> = bodies.iter().map(|body| body.get("id").cloned()).collect();
    let expected = [
        Some(Json::Text("c1".to_owned())),
        Some(Json::Text("c2".to_owned())),
    ];
    assert_eq!(ids, expected);
    let collected = log.collected();
    assert_eq!(collected.chunks, bodies);
    assert_eq!(collected.model.as_deref(), Some("gpt-4o-mini"));
    let messages: Json = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    assert_eq!(collected.messages.map(Json::List), Some(messages));
    let unlisted: JsonObject = serde_json::from_str(r#"{"messages":"hi"}"#).unwrap();
    assert_eq!(chunk_log(&unlisted, deployment).collected().messages, None);
}

// the generator writes this as its error event, so the message, type, param and status are what reaches the client
fn assert_relay_failure(item: Option<&Result<StreamItem, StreamFailure>>, status: Option<u16>) {
    let Some(Err(ended)) = item else {
        panic!("no failure at the end: {item:?}");
    };
    assert_eq!(ended.message, STREAM_FAILURE_MESSAGE);
    assert!(ended.status_code.is_some(), "{ended:?}");
    if let Some(expected) = status {
        assert_eq!(ended.status_code, Some(expected));
        assert_eq!(ended.error_type, FailureType::Null);
        assert_eq!(ended.param, FailureParam::Null);
    }
}

// an openai error event goes through the provider's own envelope, broken JSON through the relay failure
#[rstest]
#[case::error_event(r#"{"error":{"message":"m","type":"t","code":"429"}}"#, None)]
#[case::broken_json("{\"choices\":", Some(500))]
#[tokio::test]
async fn provider_error_ends_items(#[case] event: &str, #[case] status: Option<u16>) {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let log = ChunkLog::default();
    let framed = format!("data: {event}\n\n");
    let upstream = sse(&[FIRST, &framed, LAST]);
    let items: Vec<_> = items_over(&state, upstream, &log, &TaskTracker::new())
        .collect()
        .await;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_relay_failure(items.last(), status);
    assert_eq!(log.collected().chunks.len(), 1);
}

#[tokio::test]
async fn transport_error_ends_items() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let log = ChunkLog::default();
    let mut upstream = sse(&[FIRST]);
    upstream.push(Err(HttpError::Timeout));
    upstream.extend(sse(&[LAST]));
    let items: Vec<_> = items_over(&state, upstream, &log, &TaskTracker::new())
        .collect()
        .await;
    assert_eq!(items.len(), 2, "{items:?}");
    assert_relay_failure(items.last(), Some(500));
}

#[tokio::test]
async fn slot_release_without_slot() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let release = ProxySlotRelease {
        logging: Arc::clone(&state.shared.proxy_logging),
        call_id: "call-without-slot".to_owned(),
    };
    release.release_on_disconnect(&caller()).await.unwrap();
}

#[tokio::test]
async fn hidden_params_prefix_headers() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let deployment = state.executor.deployments.first().unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("abc"));
    headers.append("x-request-id", HeaderValue::from_static("def"));
    headers.insert("llm_provider-kept", HeaderValue::from_static("as-is"));
    headers.insert("x-llm_provider-inner", HeaderValue::from_static("1"));
    headers.insert("x-binary", HeaderValue::from_bytes(b"\xff").unwrap());
    headers.insert("x-ratelimit-limit-tokens", HeaderValue::from_static("90"));
    headers.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("1s"));
    headers.insert("set-cookie", HeaderValue::from_static("a=b"));
    let text = format!(
        r#"{{"model_id":"{}","additional_headers":{{"x-ratelimit-limit-tokens":"90","x-ratelimit-reset-tokens":"1s","llm_provider-kept":"as-is","llm_provider-x-request-id":"abc, def","llm_provider-x-llm_provider-inner":"1","llm_provider-x-binary":"ÿ","llm_provider-x-ratelimit-limit-tokens":"90","llm_provider-x-ratelimit-reset-tokens":"1s"}}}}"#,
        deployment.model_id
    );
    let expected: JsonObject = serde_json::from_str(&text).unwrap();
    assert_eq!(hidden_params(deployment, &headers), expected);
}

fn intake_caller(server: Option<Arc<ServerState>>) -> IntakeCaller {
    let mut headers = HeaderMap::new();
    headers.insert("x-test", HeaderValue::from_static("1"));
    IntakeCaller {
        server,
        auth: None,
        uri: Uri::from_static("/v1/chat/completions"),
        headers,
        host: None,
        client_host: None,
        event_recorder: None,
        tasks: None,
    }
}

const FLAGGED: &[u8] = br#"{"model":"chat","messages":[],"include_fallback_errors":true}"#;

#[rstest]
#[case::hidden_by_default("", false)]
#[case::exposed("general_settings:\n  expose_fallback_errors_to_caller: true\n", true)]
#[tokio::test]
async fn stream_caller_drops_flag(#[case] extra: &str, #[case] kept: bool) {
    let (_app, state) = booted(&config("127.0.0.1:1", extra)).await;
    let mut request = ChatRequest::parse(FLAGGED).unwrap();
    let caller = intake_caller(Some(state));
    let captured = stream_caller(
        &caller,
        None,
        FLAGGED,
        Some("asked".to_owned()),
        &mut request,
    )
    .expect("a caller with a server");
    assert_eq!(captured.data.contains_key("include_fallback_errors"), kept);
    assert!(!request.passthrough.contains_key("include_fallback_errors"));
    assert_eq!(
        captured.data.get("_litellm_client_requested_model"),
        Some(&Json::Text("asked".to_owned()))
    );
    assert_eq!(captured.parts.method, "POST");
    assert_eq!(captured.parts.uri, "/v1/chat/completions");
    assert_eq!(captured.parts.headers.get("x-test").unwrap(), "1");
    assert!(captured.source_key.is_none());
}

#[test]
fn bare_route_has_no_caller() {
    let mut request = ChatRequest::parse(FLAGGED).unwrap();
    let captured = stream_caller(&intake_caller(None), None, FLAGGED, None, &mut request);
    assert!(captured.is_none());
    assert!(!request.passthrough.contains_key("include_fallback_errors"));
}

#[rstest]
#[case::listed(r#"{"metadata":{"applied_guardrails":["g1","g2"]}}"#, Some("g1,g2"))]
#[case::none_applied(r#"{"metadata":{}}"#, None)]
#[tokio::test]
async fn guardrail_headers_from_data(#[case] data: &str, #[case] expected: Option<&str>) {
    let (_app, server) = booted(&config("127.0.0.1:1", "")).await;
    let (parts, ()) = Request::new(()).into_parts();
    let caller = StreamCaller {
        server,
        source_key: None,
        data: serde_json::from_str(data).unwrap(),
        parts,
    };
    let mut headers = HeaderMap::new();
    guardrail_headers(&mut headers, Some(&caller));
    let applied = headers.get("x-litellm-applied-guardrails");
    assert_eq!(applied.map(|value| value.to_str().unwrap()), expected);
    let mut untouched = HeaderMap::new();
    guardrail_headers(&mut untouched, None);
    assert!(untouched.is_empty());
}
