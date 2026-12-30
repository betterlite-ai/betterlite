#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::str;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Uri};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::types::Config;
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::api::responses_create::bridge::StampedResponse;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_http::error::HttpError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::Redactor;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::StreamLogging as _;
use futures_util::StreamExt as _;
use futures_util::stream;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::assembly::{BilledCleanup, assembled_chunks, priced_items};
use super::end_of_stream::StreamEnd;
use super::logging::ChatRequestLogging;
use super::snapshot::{ChunkLog, chunk_log};
use super::{ProxySlotRelease, guardrail_headers, hidden_params, stream_caller};
use crate::api::request_intake::IntakeCaller;
use crate::api::responses_routes::processing::priced;
use crate::app::inference::stream_generator::stream_generator;
use crate::cost_service::stream_billing::Charge;
use crate::data_generator_select::{AsyncDataGenerator as _, GeneratorInput};
use crate::proxy_router::tests::router_over;
use crate::routes::chat::streaming::items::{UpstreamItems, upstream_items};
use crate::routing::simple_shuffle::pick_deployment;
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

pub(crate) const FIRST: &str = concat!(
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":null}]}"#,
    "\n\n"
);
pub(crate) const LAST: &str = concat!(
    r#"data: {"id":"c2","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[{"index":0,"delta":{"content":"bye"},"finish_reason":"stop"}]}"#,
    "\n\n"
);
pub(crate) const DONE: &str = "data: [DONE]\n\n";

pub(crate) fn config(upstream: &str, extra: &str) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: sk-test\n      api_base: http://{upstream}/v1\n{extra}"
    )
}

pub(crate) async fn booted(yaml: &str) -> (Router, Arc<ServerState>) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    boot_with_env(&config, BTreeMap::new()).await
}

async fn boot_with_env(
    config: &Config,
    environment: BTreeMap<String, String>,
) -> (Router, Arc<ServerState>) {
    let chat = chat_executor(config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let mut shared = shared_from_process(config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    Arc::get_mut(&mut shared)
        .unwrap()
        .environment
        .extend(environment);
    application(config, chat, shared, &TaskTracker::new())
        .await
        .unwrap()
}

pub(super) fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

// a streamed acompletion's logging object, as the chat route's B012 state would hold it
pub(crate) fn logging_state() -> LoggingState {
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

pub(crate) async fn assert_invalid_content(event: &str) {
    let chunks = [FIRST, USAGE, event].map(|frame| {
        let data = frame.strip_prefix("data: ").unwrap();
        serde_json::from_str(data).unwrap()
    });
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let calls = state.chat_calls().unwrap();
    let _error = assembled_chunks(&chunks, None, SystemTime::now(), Some(&calls.counter))
        .await
        .unwrap_err();
}

pub(crate) const USAGE: &str = concat!(
    r#"data: {"id":"c3","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","#,
    r#""choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
    "\n\n"
);

#[test]
fn charge_keeps_provider() {
    assert_eq!(Charge("xai", Decimal::ZERO).provider(), Some("xai"));
}

pub(crate) const WITH_USAGE: &str = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
pub(crate) const PRIORITY_REQUEST: &str = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"service_tier":"priority","stream":true,"stream_options":{"include_usage":true}}"#;

#[derive(Deserialize)]
struct UsageFrame {
    usage: Option<Usage>,
}

pub(crate) fn final_usage(text: &str) -> Usage {
    let mut records = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .filter_map(|data| serde_json::from_str::<UsageFrame>(data).unwrap().usage);
    let usage = records.next().expect("a usage chunk");
    assert_eq!(records.next(), None, "{text}");
    usage
}

// The router has the full model_info that a database sync would have registered, distinct from the YAML rates.
pub(crate) async fn send(
    path: &str,
    body: &'static str,
    mime: &str,
    answer: &str,
    defaults: &str,
) -> Response {
    let fixture = reply("200 OK", &[("content-type", mime)], answer);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let rates = format!(
        "{defaults}      input_cost_per_token: 7\n      output_cost_per_token: 8\n    model_info: {{id: priced}}\n  - model_name: other\n    litellm_params: {{model: openai/gpt-4o, api_key: sk-test}}\n    model_info: {{id: other}}\n"
    );
    let (app, server) = booted(&config(&upstream.address.to_string(), &rates)).await;
    let entries = serde_json::from_str(
        r#"[{"model_name":"other","litellm_params":{"model":"openai/gpt-4o"},
            "model_info":{"id":"other","input_cost_per_token":9,"output_cost_per_token":10}},{
        "model_name":"chat","litellm_params":{"model":"openai/gpt-4o-mini"},
        "model_info":{"id":"priced","input_cost_per_token":0.1,"output_cost_per_token":0.2,
            "output_cost_per_reasoning_token":0.5,"input_cost_per_token_priority":0.3,"output_cost_per_token_priority":0.4,
            "file_search_cost_per_1k_calls":0.07,"search_context_cost_per_query":{"search_context_size_low":0.01,"search_context_size_medium":0.03,"search_context_size_high":0.09}}
    }]"#,
    )
    .unwrap();
    let router = router_over(&server.config, entries);
    assert!(server.shared.router_views.handle.install(router));
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    upstream.finish().unwrap();
    response
}

pub(crate) async fn chat_usage(usage: &str, request: &'static str, defaults: &str) -> Usage {
    let frames = format!("{FIRST}{usage}{DONE}");
    let path = "/v1/chat/completions";
    let response = send(path, request, "text/event-stream", &frames, defaults).await;
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.ends_with(DONE), "{text}");
    final_usage(text)
}

#[tokio::test]
async fn chat_matches_responses_cost() {
    let answer = r#"{"id":"resp_a","object":"response","created_at":1741476542,"status":"completed","model":"gpt-4o-mini","output":[],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
    let request = r#"{"model":"chat","input":"hi"}"#;
    let response = send("/v1/responses", request, "application/json", answer, "").await;
    let header = response.headers().get("x-litellm-response-cost").unwrap();
    let cost: Decimal = header.to_str().unwrap().parse().unwrap();
    assert_eq!(cost, Decimal::new(8, 1));
    let stream = chat_usage(&format!("{LAST}{USAGE}"), WITH_USAGE, "")
        .await
        .cost;
    assert_eq!(stream, Some(cost));
}

#[rstest]
#[case::reported_zero(r#""cost":0"#, Decimal::ZERO)]
#[case::reported_fraction(r#""cost":0.0375"#, Decimal::new(375, 4))]
#[case::missing_cost(r#""cost":null"#, Decimal::new(8, 1))]
#[case::cache_read(
    r#""prompt_tokens_details":{"cached_tokens":1}"#,
    Decimal::new(700_000_075, 9)
)]
#[tokio::test]
async fn deployment_usage_cost(#[case] field: &str, #[case] expected: Decimal) {
    let counts = format!(r#""total_tokens":5,{field}"#);
    let usage = format!("{LAST}{USAGE}").replace(r#""total_tokens":5"#, &counts);
    assert_eq!(
        chat_usage(&usage, WITH_USAGE, "").await.cost,
        Some(expected)
    );
}

#[rstest]
#[case::requested("", Decimal::new(18, 1))]
#[case::served_default(r#","service_tier":"default""#, Decimal::new(8, 1))]
#[tokio::test]
async fn priority_cost(#[case] tier: &str, #[case] expected: Decimal) {
    let last = LAST.replace(r#""created":7"#, &format!(r#""created":7{tier}"#));
    let stream = chat_usage(&format!("{last}{USAGE}"), PRIORITY_REQUEST, "")
        .await
        .cost;
    assert_eq!(stream, Some(expected));
}

#[rstest]
#[case::configured(
    "      input_cost_per_token: 1\n      output_cost_per_token: 2\n",
    Some(Decimal::from(8_i32))
)]
#[case::unpriced(
    "      input_cost_per_token: 0\n      output_cost_per_token: 0\n",
    None
)]
#[case::base("    model_info: {base_model: gpt-4o}\n", Some(Decimal::new(35, 6)))]
#[case::schedule(
    "    model_info: {off_peak_pricing: {hours_utc: '00:00-00:00', input_cost_per_token: 1, output_cost_per_token: 2}}\n",
    Some(Decimal::from(8_i32))
)]
#[case::catalog("", Some(Decimal::new(21, 7)))]
#[tokio::test]
async fn stream_without_router(#[case] rates: &str, #[case] expected: Option<Decimal>) {
    let (status, text) = streamed(rates, WITH_USAGE, Tail::Immediate).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    assert_eq!(final_usage(&text).cost, expected);
}

#[rstest]
#[case::split("", "", Decimal::new(8, 1))]
#[case::early_zero(r#","cost":0"#, "", Decimal::ZERO)]
#[case::early_charge(r#","cost":0.04"#, "", Decimal::new(4, 2))]
#[case::last_report(r#","cost":0.04"#, r#","cost":0.17"#, Decimal::new(17, 2))]
#[tokio::test]
async fn split_usage(#[case] early: &str, #[case] late: &str, #[case] expected: Decimal) {
    let prompt = USAGE.replace(
        r#""completion_tokens":3,"total_tokens":5"#,
        &format!(r#""completion_tokens":0,"total_tokens":2{early}"#),
    );
    let completion = USAGE
        .replace(
            r#""prompt_tokens":2"#,
            &format!(r#""prompt_tokens":0{late}"#),
        )
        .replace(r#""total_tokens":5"#, r#""total_tokens":3"#);
    let usage = chat_usage(&format!("{prompt}{LAST}{completion}"), WITH_USAGE, "").await;
    assert_eq!(usage.prompt_tokens, 2);
    assert_eq!(usage.completion_tokens, 3);
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(expected));
}

#[tokio::test]
async fn split_cache_and_tools() {
    let details = r#""completion_tokens":0,"prompt_tokens_details":{"cached_tokens":1},"server_tool_use":{"web_search_requests":2},"cost":0.07"#;
    let prompt = USAGE.replace(r#""completion_tokens":3"#, details);
    let completion = USAGE.replace(r#""prompt_tokens":2"#, r#""prompt_tokens":0"#);
    let usage = chat_usage(&format!("{prompt}{LAST}{completion}"), WITH_USAGE, "").await;
    assert_eq!(usage.prompt_tokens_details.unwrap().cached_tokens, Some(1));
    assert_eq!(usage.server_tool_use.unwrap().web_search_requests, Some(2));
    assert_eq!(usage.cost, Some(Decimal::new(7, 2)));
}

#[tokio::test]
async fn estimated_usage_cost() {
    let ending = LAST.replace("bye", "");
    let usage = chat_usage(&ending, WITH_USAGE, "").await;
    assert_eq!(usage.completion_tokens, 1);
    assert!(usage.prompt_tokens > 0);
    let prompt = Decimal::new(usage.prompt_tokens, 1);
    assert_eq!(usage.cost, prompt.checked_add(Decimal::new(2, 1)));
}

#[tokio::test]
async fn reasoning_cost() {
    let reasoning = LAST.replace(r#""content":"bye""#, r#""reasoning_content":"think""#);
    let usage = chat_usage(&format!("{reasoning}{USAGE}"), WITH_USAGE, "").await;
    let details = usage.completion_tokens_details.unwrap();
    assert_eq!(details.reasoning_tokens, Some(1));
    assert_eq!(details.text_tokens, Some(2));
    assert_eq!(usage.cost, Some(Decimal::new(11, 1)));
}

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
    inner: BilledCleanup,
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

pub(crate) fn sse(frames: &[&str]) -> Vec<Result<Vec<u8>, HttpError>> {
    frames
        .iter()
        .map(|frame| Ok(frame.as_bytes().to_vec()))
        .collect()
}

pub(crate) fn item_source(
    state: &ServerState,
    upstream: Vec<Result<Vec<u8>, HttpError>>,
    log: &ChunkLog,
    tracker: &TaskTracker,
) -> UpstreamItems {
    UpstreamItems {
        upstream: stream::iter(upstream).chain(stream::pending()).boxed(),
        model: "chat".to_owned(),
        include_usage: false,
        counter: Arc::clone(&state.chat_calls().unwrap().counter),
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
            cache: None,
            failure: None,
        },
    }
}

fn items_over(
    state: &ServerState,
    upstream: Vec<Result<Vec<u8>, HttpError>>,
    log: &ChunkLog,
    tracker: &TaskTracker,
) -> ItemStream {
    let source = item_source(state, upstream, log, tracker);
    upstream_items(source, state.executor.deployments.first().unwrap())
}

pub(crate) async fn billed_stream(
    state: &Arc<ServerState>,
    slot: usize,
    headers: &HeaderMap,
    body: &str,
) -> Usage {
    let log = ChunkLog::default();
    let deployment = &state.executor.deployments[slot];
    let model = deployment.litellm_model.split_once('/').unwrap().1;
    let frames = [FIRST, LAST, USAGE, DONE].map(|event| event.replace("gpt-4o-mini", model));
    let raw = frames.each_ref().map(String::as_str);
    let mut source = item_source(state, sse(&raw), &log, &TaskTracker::new());
    source.hidden = hidden_params(deployment, headers);
    source.include_usage = true;
    let request = ChatRequest::parse(body.as_bytes()).unwrap();
    let counter = Arc::clone(&state.chat_calls().unwrap().counter);
    let selected = Some((slot, counter, SystemTime::now()));
    let (items, _billing) = priced_items(source, deployment, Arc::clone(state), &request, selected);
    let last = items.collect::<Vec<_>>().await.pop().unwrap().unwrap();
    let StreamItem::Chunk(chunk) = last else {
        panic!("missing usage chunk");
    };
    let frame: UsageFrame =
        serde_json::from_slice(&serde_json::to_vec(&chunk.body).unwrap()).unwrap();
    frame.usage.unwrap()
}

#[rstest]
#[case::first(0_usize, 8_i32)]
#[case::second(1_usize, 18_i32)]
#[tokio::test]
async fn same_id_uses_selected_slot(#[case] slot: usize, #[case] expected: i32) {
    let frames = format!("{FIRST}{LAST}{USAGE}{DONE}");
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let address = upstream.address.to_string();
    let first = config(
        &address,
        "      input_cost_per_token: 1\n      output_cost_per_token: 2\n    model_info: {id: shared}\n",
    );
    let other = config(
        &address,
        "      input_cost_per_token: 3\n      output_cost_per_token: 4\n    model_info: {id: shared}\n",
    );
    let second = other.strip_prefix("model_list:\n").unwrap();
    let (app, state) = booted(&format!("{first}{second}")).await;
    let executor = &state.executor;
    let rows = &executor.deployments;
    assert_eq!(rows[0].model_id, rows[1].model_id);
    // Replay the shuffle so identical public IDs and weights still exercise each startup slot.
    let target = &rows[slot];
    let seed = (0..64_u64)
        .find(|seed| {
            *executor.random.lock().unwrap() = StdRng::seed_from_u64(*seed);
            let picked = pick_deployment(executor, "chat").unwrap();
            ptr::addr_eq(picked, target)
        })
        .unwrap();
    *executor.random.lock().unwrap() = StdRng::seed_from_u64(seed);
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(WITH_USAGE))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let usage = final_usage(str::from_utf8(&bytes).unwrap());
    assert_eq!(usage.cost, Some(Decimal::from(expected)));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn regional_cost_on_both_routes() {
    let yaml =
        config("eu.api.openai.com", "    model_info: {id: priced}\n").replace("http:", "https:");
    let (_app, state) = booted(&yaml).await;
    let entries = serde_json::from_str(
        r#"[{
        "model_name":"chat","litellm_params":{"model":"openai/gpt-4o-mini"},
        "model_info":{"id":"priced","input_cost_per_token":0.1,"output_cost_per_token":0.2,
            "regional_processing_uplift_multiplier_eu":1.1}
    }]"#,
    )
    .unwrap();
    assert!(
        state
            .shared
            .router_views
            .handle
            .install(router_over(&state.config, entries))
    );
    let chat = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
    let expected = Decimal::new(88, 2);
    assert_eq!(chat.cost, Some(expected));
    let answer = r#"{"id":"resp_a","created_at":7,"model":"gpt-4o-mini","output":[],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
    let result = ResponsesResult::Responses(Box::new(StampedResponse {
        response: serde_json::from_str(answer).unwrap(),
        hidden: serde_json::from_str(r#"{"custom_llm_provider":"openai"}"#).unwrap(),
    }));
    let priced_result = priced(&state, result, Some(0), &Object::new()).await;
    let ResponsesResult::Responses(stamped) = priced_result else {
        panic!("expected a Responses answer");
    };
    assert_eq!(
        stamped.hidden.get("response_cost"),
        Some(&decimal_json(expected))
    );
}

#[rstest]
#[case::reserved("true", None, None)]
#[case::explicit_false("true", Some("false"), None)]
#[case::disabled("false", Some("true"), None)]
#[case::spillover("true", Some("true"), Some(Decimal::new(21, 7)))]
#[tokio::test]
async fn ptu_charge(
    #[case] enabled: &str,
    #[case] spilled: Option<&'static str>,
    #[case] expected: Option<Decimal>,
) {
    let yaml = config("test.openai.azure.com", "    model_info: {id: reserved}\n")
        .replace("http:", "https:")
        .replace("openai/gpt", "azure/gpt");
    let environment =
        BTreeMap::from([(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), enabled.to_owned())]);
    let parsed = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .unwrap();
    let (_app, state) = boot_with_env(&parsed, environment).await;
    let entries = serde_json::from_str(r#"[{
        "model_name":"chat","litellm_params":{"model":"azure/gpt-4o-mini"},
        "model_info":{"id":"reserved","input_cost_per_token":0,"output_cost_per_token":0,
            "team_id":"owner","ptu_count":10,"cost_per_ptu_per_hour":2,"ptu_effective_from":"2026-01-01T00:00:00Z"}
    }]"#).unwrap();
    let router = router_over(&state.config, entries);
    assert!(state.shared.router_views.handle.install(router));
    let mut headers = HeaderMap::new();
    if let Some(value) = spilled {
        headers.insert("x-ms-is-spilled-over", HeaderValue::from_static(value));
    }
    assert_eq!(
        billed_stream(&state, 0, &headers, WITH_USAGE).await.cost,
        expected
    );
}

#[tokio::test]
async fn unrouted_usage_keeps_cost() {
    let prices = "      input_cost_per_token: 1\n      output_cost_per_token: 2\n";
    let (_app, state) = booted(&config("127.0.0.1:1", prices)).await;
    let log = ChunkLog::default();
    let prompt = USAGE.replace(
        r#""completion_tokens":3"#,
        r#""completion_tokens":0,"cost":0.04"#,
    );
    let completion = USAGE.replace(r#""prompt_tokens":2"#, r#""prompt_tokens":0"#);
    let mut source = item_source(
        &state,
        sse(&[FIRST, &prompt, LAST, &completion, DONE]),
        &log,
        &TaskTracker::new(),
    );
    source.include_usage = true;
    let deployment = state.executor.deployments.first().unwrap();
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let (items, _billing) = priced_items(source, deployment, Arc::clone(&state), &request, None);
    let chunks: Vec<_> = items.collect().await;
    let Some(Ok(StreamItem::Chunk(last))) = chunks.last() else {
        panic!("missing usage chunk");
    };
    let frame: UsageFrame =
        serde_json::from_slice(&serde_json::to_vec(&last.body).unwrap()).unwrap();
    let usage = frame.usage.unwrap();
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(Decimal::new(4, 2)));
    assert_eq!(chunks.len(), 4);
    // Both usage-only reports stay in the snapshot for disconnect cleanup.
    assert_eq!(log.collected().chunks.len(), 6);
}

#[tokio::test]
async fn hidden_usage_is_billed() {
    let prices = "      input_cost_per_token: 1\n      output_cost_per_token: 2\n";
    let (_app, state) = booted(&config("127.0.0.1:1", prices)).await;
    let log = ChunkLog::default();
    let upstream = sse(&[FIRST, LAST, USAGE, DONE]);
    let source = item_source(&state, upstream, &log, &TaskTracker::new());
    let deployment = state.executor.deployments.first().unwrap();
    let request = ChatRequest::parse(br#"{"model":"chat","messages":[],"stream":true}"#).unwrap();
    let counter = Arc::clone(&state.chat_calls().unwrap().counter);
    let selected = Some((0, Arc::clone(&counter), SystemTime::now()));
    let (items, _billing) =
        priced_items(source, deployment, Arc::clone(&state), &request, selected);
    let client: Vec<_> = items.collect().await;
    assert_eq!(client.len(), 3);
    let stored = log.collected();
    let assembled = assembled_chunks(&stored.chunks, None, SystemTime::now(), Some(&counter))
        .await
        .unwrap()
        .unwrap();
    let frame: UsageFrame =
        serde_json::from_slice(&serde_json::to_vec(&assembled).unwrap()).unwrap();
    let usage = frame.usage.unwrap();
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}

fn cleanup_for(
    tracker: &TaskTracker,
    released: &Arc<AtomicUsize>,
) -> Arc<DisconnectCleanup<UserAPIKeyAuth>> {
    Arc::new(DisconnectCleanup {
        logging: Arc::new(ChatRequestLogging {
            logged: None,
            tracker: tracker.clone(),
            now: SystemTime::now,
        }),
        slots: Arc::new(CountedRelease(Arc::clone(released))),
        tracker: tracker.clone(),
        disable_streaming_logging: true,
    })
}

#[tokio::test]
async fn dropped_body_cleans_up_once() {
    let prices = "      input_cost_per_token: 1\n      output_cost_per_token: 2\n";
    let (_app, state) = booted(&config("127.0.0.1:1", prices)).await;
    let tracker = TaskTracker::new();
    let released = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = ChunkLog::default();
    let source = item_source(&state, sse(&[USAGE, FIRST]), &log, &tracker);
    let deployment = state.executor.deployments.first().unwrap();
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let counter = Arc::clone(&state.chat_calls().unwrap().counter);
    let selected = Some((0, counter, SystemTime::now()));
    let (items, billing) = priced_items(source, deployment, Arc::clone(&state), &request, selected);
    let cleanup = SeenCleanup {
        inner: BilledCleanup(cleanup_for(&tracker, &released), billing),
        seen: Arc::clone(&seen),
    };
    let generator = stream_generator(&state, Arc::new(cleanup), None).await;
    let mut body = generator.generate(GeneratorInput {
        response: StreamSource {
            items,
            hidden: JsonObject::new(),
            snapshot: Some(Arc::new(log.clone())),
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
    assert_eq!(*seen.lock().unwrap(), vec![(true, 2)]);
    assert_eq!(released.load(Ordering::SeqCst), 1);
    assert_disconnect_usage(&log);
}

fn assert_disconnect_usage(log: &ChunkLog) {
    let snapshot = log.collected();
    let frame: UsageFrame =
        serde_json::from_slice(&serde_json::to_vec(snapshot.chunks.last().unwrap()).unwrap())
            .unwrap();
    let usage = frame.usage.unwrap();
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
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
    let bodies: Vec<_> = items_over(&state, after_done, &log, &tracker)
        .map(|item| {
            let Ok(StreamItem::Chunk(mut chunk)) = item else {
                panic!("not a chunk: {item:?}");
            };
            let model = Json::Text("gpt-4o-mini".to_owned());
            let alias = chunk.body.insert("model".to_owned(), model);
            assert_eq!(alias, Some(Json::Text("chat".to_owned())));
            chunk.body
        })
        .collect()
        .await;
    assert_split_stop(&bodies);
    let collected = log.collected();
    let (terminal, deltas) = collected.chunks.split_last().unwrap();
    assert_eq!(deltas, bodies);
    let frame: UsageFrame = serde_json::from_slice(&serde_json::to_vec(terminal).unwrap()).unwrap();
    let usage = frame.usage.unwrap();
    assert!(usage.completion_tokens > 0);
    assert_eq!(usage.cost, None);
    assert_eq!(collected.model.as_deref(), Some("gpt-4o-mini"));
    let messages: Json = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    assert_eq!(collected.messages.map(Json::List), Some(messages));
    let unlisted: JsonObject = serde_json::from_str(r#"{"messages":"hi"}"#).unwrap();
    assert_eq!(chunk_log(&unlisted, deployment).collected().messages, None);
}

fn assert_split_stop(bodies: &[JsonObject]) {
    let ids: Vec<_> = bodies.iter().map(|body| body.get("id").cloned()).collect();
    let expected = ["c1", "c2", "c2"].map(|id| Some(Json::Text(id.to_owned())));
    assert_eq!(ids, expected);
    let events = serde_json::to_value(bodies).unwrap();
    assert_eq!(events.pointer("/1/choices/0/delta/content").unwrap(), "bye");
    assert!(events.pointer("/1/choices/0/finish_reason").is_none());
    assert_eq!(
        events.pointer("/2/choices/0/finish_reason").unwrap(),
        "stop"
    );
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

#[tokio::test]
async fn stream_caller_drops_flag_from_the_provider_request_only() {
    let (_app, state) = booted(&config("127.0.0.1:1", "")).await;
    let mut request = ChatRequest::parse(FLAGGED).unwrap();
    let caller = intake_caller(Some(state));
    let captured = stream_caller(&caller, FLAGGED, Some("asked".to_owned()), &mut request)
        .expect("a caller with a server");
    // the pre-call step owns the data's copy of the flag, so the body's data reaches the stream as sent
    assert!(captured.data.contains_key("include_fallback_errors"));
    assert!(!request.passthrough.contains_key("include_fallback_errors"));
    assert!(captured.logging.is_none());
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
    let captured = stream_caller(&intake_caller(None), FLAGGED, None, &mut request);
    assert!(captured.is_none());
    assert!(!request.passthrough.contains_key("include_fallback_errors"));
}

#[rstest]
#[case::listed(r#"{"metadata":{"applied_guardrails":["g1","g2"]}}"#, Some("g1,g2"))]
#[case::none_applied(r#"{"metadata":{}}"#, None)]
#[test]
fn guardrail_headers_from_data(#[case] data: &str, #[case] expected: Option<&str>) {
    let read: JsonObject = serde_json::from_str(data).unwrap();
    let mut headers = HeaderMap::new();
    guardrail_headers(&mut headers, &read);
    let applied = headers.get("x-litellm-applied-guardrails");
    assert_eq!(applied.map(|value| value.to_str().unwrap()), expected);
}
mod relay;
pub(crate) mod relay_fixture;
