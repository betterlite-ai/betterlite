mod azure;
mod walk_supabase;
use futures_util::future::join;
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::response_id_codecs::response::decode_response_id;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::registry::sink::{CallbackEvent, CallbackSink};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use http::Request;
use http::header::CONTENT_TYPE;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use std::str::FromStr as _;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::sync::mpsc::{Receiver, channel};
use tokio::task::JoinSet;
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async, accept_hdr_async};

use super::super::{
    PATH, Socket, SocketError, attempt::ResponsesAttempt, attempt::plan::prepare, live::gateway,
};
use super::FLAT;
use super::network::{Client, connect, receive, refused, server};
use super::wiring::Records;
use crate::api::realtime_websocket_route::attempt::tests::completed;
use crate::api::realtime_websocket_route::tests::CaptureRequest;
use crate::app::callbacks::hooks::booted;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::state::CallbackEntry;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const LIMIT: Duration = Duration::from_secs(10);
const FIRST: &str =
    r#"{"type":"response.create","model":"gpt-4o","service_tier":"auto","input":"hello"}"#;
const FAIL: &str =
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad input"}}"#;

struct Session {
    state: Arc<ServerState>,
    client: Client,
    upstream: TcpListener,
    stream: TcpStream,
    input: Receiver<CallbackEvent>,
}

fn session_state(
    address: SocketAddr,
    params: &str,
    retries: Option<u32>,
    environment: Option<&str>,
) -> Arc<ServerState> {
    let primary = params.replace("PROVIDER", &address.to_string());
    let setting = retries.map_or_else(String::new, |count| format!("num_retries: {count}, "));
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
litellm_settings: {{reasoning_auto_summary: true}}
router_settings: {{{setting}fallbacks: [{{primary: [backup]}}]}}
model_list:
  - model_name: primary
    model_info: {{id: primary-id}}
    litellm_params: {{{primary}}}
  - model_name: backup
    model_info: {{id: backup-id}}
    litellm_params:
      model: openai/gpt-4o
      api_base: http://{address}/v1
      api_key: sk-backup
      max_output_tokens: 123
      reasoning_effort: medium
      extra_body: {{service_tier: flex}}"
    );
    let mut lookup = BTreeMap::from([(
        "REALTIME_WEBSOCKET_MAX_MESSAGE_SIZE_BYTES".to_owned(),
        "1024".to_owned(),
    )]);
    if let Some(key) = environment {
        lookup.insert(key.to_owned(), "environment-key".to_owned());
    }
    let variables = lookup.clone();
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let mut state = state_in(&config, variables);
    Arc::get_mut(&mut state).unwrap().azure_runtime.sources = Some(Arc::new(azure::Issuer));
    assert!(install_router(&state, false));
    state
}

async fn open(tasks: &mut JoinSet<()>, params: &str, retries: Option<u32>) -> Session {
    open_with(tasks, params, retries, None).await
}

async fn open_with(
    tasks: &mut JoinSet<()>,
    params: &str,
    retries: Option<u32>,
    env: Option<&str>,
) -> Session {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let state = session_state(address, params, retries, env);
    let (sender, input) = channel(10);
    let identity = CallbackIdentity {
        class_name: "input-observer".to_owned(),
        attributes: IndexMap::new(),
    };
    let _registered = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Channel(sender),
        CallbackList::Input,
    );
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=primary", app, tasks, "beta").await;
    client.send(Message::text(FIRST)).await.unwrap();
    let (stream, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
    Session {
        state,
        client,
        upstream,
        stream,
        input,
    }
}

#[rstest]
#[case::missing_base("model: azure/gpt-4o, api_key: sk-first")]
#[case::invalid_credential(
    "model: azure/gpt-4o, api_base: http://PROVIDER, tenant_id: tenant, client_id: client, client_secret: secret"
)]
#[tokio::test]
async fn walk_fallback_after_raise(#[case] params: &str) {
    let mut tasks = JoinSet::new();
    let Session {
        mut client, stream, ..
    } = open(&mut tasks, params, Some(0)).await;
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    let request = captured.unwrap();
    assert_eq!(
        request.headers().get("authorization").unwrap(),
        "Bearer sk-backup"
    );
    assert_eq!(
        request.headers().get("content-type").unwrap(),
        "application/json"
    );
    let frame: JsonObject =
        serde_json::from_str(receive(&mut backend).await.to_text().unwrap()).unwrap();
    let expected: JsonObject = serde_json::from_str(r#"{"type":"response.create","model":"gpt-4o","input":"hello","service_tier":"flex","max_output_tokens":123,"reasoning":{"effort":"medium","summary":"detailed"}}"#).unwrap();
    assert_eq!(frame, expected);
    let reply = Message::text(r#"{"type":"response.created","response":{"id":"resp_1"}}"#);
    backend.send(reply).await.unwrap();
    let event: JsonObject =
        serde_json::from_str(receive(&mut client).await.to_text().unwrap()).unwrap();
    let Some(Json::Object(response)) = event.get("response") else {
        panic!("missing response")
    };
    let Some(Json::Text(id)) = response.get("id") else {
        panic!("missing response id")
    };
    let decoded = decode_response_id(id);
    assert_eq!(decoded.model_id, Some(Some("backup-id".to_owned())));
    assert_eq!(decoded.response_id.as_deref(), Some("resp_1"));
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[rstest]
#[case::router_retries(Some(2), Some(0), 1)]
#[case::deployment_retries(Some(0), Some(1), 2)]
#[case::default_retries(None, None, 3)]
#[tokio::test]
async fn walk_deployment_retries(
    #[case] router_count: Option<u32>,
    #[case] deployment: Option<u32>,
    #[case] expected: u64,
) {
    let mut tasks = JoinSet::new();
    let setting = deployment.map_or_else(String::new, |count| format!(", num_retries: {count}"));
    let params = format!("model: azure/gpt-4o, api_key: sk-first{setting}");
    let Session {
        state,
        stream,
        mut client,
        ..
    } = open(&mut tasks, &params, router_count).await;
    let mut backend = accept_async(stream).await.unwrap();
    let _frame = receive(&mut backend).await;
    let calls = state.shared.router_calls.get().unwrap();
    {
        let counts = calls.completion.counters.lock().unwrap();
        assert_eq!(counts.get("azure/gpt-4o").unwrap().total, expected);
        assert_eq!(counts.get("primary").unwrap().fail, expected);
        assert_eq!(counts.get("openai/gpt-4o").unwrap().total, 1)
    };
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = ["primary-id".to_owned()];
    assert!(
        runtime
            .cooldowns
            .local_cooling_ids(&ids)
            .unwrap()
            .is_empty()
    );
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

const OPENAI: &str = "model: openai/gpt-4o, api_key: sk-first, api_base: http://PROVIDER/v1";

#[tokio::test]
async fn walk_refusal_not_retried() {
    let mut tasks = JoinSet::new();
    let Session {
        state,
        client,
        upstream,
        mut stream,
        ..
    } = open(&mut tasks, OPENAI, Some(2)).await;
    stream
        .write_all(b"HTTP/1.1 429 Error\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    refused(client).await;
    completed(&state, "openai/gpt-4o", 1).await;
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_dial_failure() {
    let mut tasks = JoinSet::new();
    let Session {
        state,
        mut client,
        upstream,
        stream,
        ..
    } = open(&mut tasks, OPENAI, Some(2)).await;
    drop(stream);
    let Message::Close(Some(close)) = receive(&mut client).await else {
        panic!("expected close without an error frame")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert!(close.reason.as_str().starts_with("Internal server error: "));
    completed(&state, "openai/gpt-4o", 1).await;
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}

#[rstest]
#[case::key("api_key: sk-azure", "Bearer sk-azure", Some("sk-azure"))]
#[case::secret(
    "tenant_id: tenant, client_id: client, client_secret: good",
    "Bearer issued",
    None
)]
#[case::token("azure_ad_token: test-token", "Bearer test-token", None)]
#[tokio::test]
async fn walk_azure_handshake(#[case] auth: &str, #[case] bearer: &str, #[case] key: Option<&str>) {
    let mut tasks = JoinSet::new();
    let params = format!("model: azure/gpt-4o, api_base: http://PROVIDER, {auth}");
    let Session {
        stream, mut client, ..
    } = open(&mut tasks, &params, Some(0)).await;
    inspect_azure(stream, bearer, key).await;
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

async fn inspect_azure(stream: TcpStream, bearer: &str, key: Option<&str>) {
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    let request = captured.unwrap();
    assert_eq!(request.uri().path(), "/openai/v1/responses");
    assert_eq!(request.headers().get("authorization").unwrap(), bearer);
    assert_eq!(
        request
            .headers()
            .get("api-key")
            .map(|value| value.to_str().unwrap()),
        key
    );
    let _first = receive(&mut backend).await;
}

#[rstest]
#[case::openai("AZURE_OPENAI_API_KEY")]
#[case::azure("AZURE_API_KEY")]
#[tokio::test]
async fn walk_azure_environment(#[case] variable: &str) {
    let mut tasks = JoinSet::new();
    let params = "model: azure/gpt-4o, api_base: http://PROVIDER";
    let Session {
        stream, mut client, ..
    } = open_with(&mut tasks, params, Some(0), Some(variable)).await;
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    let request = captured.unwrap();
    assert_eq!(request.uri().path(), "/openai/v1/responses");
    assert_eq!(request.headers().get("api-key").unwrap(), "environment-key");
    let _first = receive(&mut backend).await;
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_azure_grant_error() {
    let state = session_state("127.0.0.1:8080".parse().unwrap(), OPENAI, Some(0), None);
    let mut row = state.executor.deployments.first().unwrap().clone();
    row.api_key = None;
    let args: JsonObject = serde_json::from_str(
        r#"{"tenant_id":"tenant","client_id":"client","client_secret":"blocked"}"#,
    )
    .unwrap();
    let Err(error) = prepare(&state, &row, &args, "azure", "gpt-4o".to_owned()).await else {
        panic!("expected failed grant")
    };
    assert_eq!(class_status(&error), Some(401));
}

#[rstest]
#[case::global_key(
    "azure/gpt-4o",
    "api_key: global-key",
    "",
    "Bearer global-key",
    Some("global-key")
)]
#[case::azure_ai(
    "azure_ai/gpt-4o",
    "api_key: global-key",
    "",
    "Bearer provider-key",
    Some("provider-key")
)]
#[case::openai_key(
    "azure/gpt-4o",
    "openai_key: global-openai",
    "",
    "Bearer global-openai",
    Some("global-openai")
)]
#[case::vault("azure/gpt-4o", "", "", "Bearer live-token", None)]
#[case::explicit_token(
    "azure/gpt-4o",
    "",
    ", azure_ad_token: explicit",
    "Bearer explicit",
    None
)]
#[tokio::test]
async fn walk_azure_key_precedence(
    #[case] model: &str,
    #[case] global: &str,
    #[case] params: &str,
    #[case] bearer: &str,
    #[case] key: Option<&str>,
) {
    let mut tasks = JoinSet::new();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let (state, reader) = azure_state(address, model, global, params);
    let _client = start_primary(state, &mut tasks).await;
    let (stream, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
    inspect_azure(stream, bearer, key).await;
    let requested = reader
        .reads
        .lock()
        .unwrap()
        .iter()
        .any(|name| name == "AZURE_AD_TOKEN");
    assert_eq!(requested, global.is_empty() && params.is_empty());
    tasks.shutdown().await;
}

fn azure_state(
    address: SocketAddr,
    model: &str,
    global: &str,
    params: &str,
) -> (Arc<ServerState>, Arc<RecordingReader>) {
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
litellm_settings: {{{global}}}
model_list:
  - model_name: primary
    litellm_params: {{model: {model}, api_base: http://{address}/openai/v1/responses{params}}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let reader = install_secret(&state, "AZURE_AD_TOKEN", "live-token");
    reader
        .answers
        .lock()
        .unwrap()
        .insert("AZURE_AI_API_KEY".to_owned(), "provider-key".to_owned());
    (state, reader)
}

async fn start_primary(state: Arc<ServerState>, tasks: &mut JoinSet<()>) -> Client {
    assert!(install_router(&state, false));
    let app = router(state, Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=primary", app, tasks, "beta").await;
    client.send(Message::text(FIRST)).await.unwrap();
    client
}

#[tokio::test]
async fn walk_unknown_provider_no_retry() {
    let mut tasks = JoinSet::new();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
router_settings: {{num_retries: 2}}
model_list:
  - model_name: primary
    litellm_params: {{model: vendor-model, custom_llm_provider: openai, api_base: http://{address}}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let mut client = start_primary(Arc::clone(&state), &mut tasks).await;
    let frame: JsonObject =
        serde_json::from_str(receive(&mut client).await.to_text().unwrap()).unwrap();
    assert_eq!(frame.get("type"), Some(&Json::Text("error".to_owned())));
    assert_count(&frame, "status", 400);
    let Some(Json::Object(error)) = frame.get("error") else {
        panic!("missing websocket error")
    };
    assert_eq!(
        error.get("type"),
        Some(&Json::Text("invalid_request_error".to_owned()))
    );
    let calls = state.shared.router_calls.get().unwrap();
    {
        let counts = calls.completion.counters.lock().unwrap();
        assert_eq!(counts.get("vendor-model").unwrap().total, 1);
    }
    assert!(upstream.accept().now_or_never().is_none());
    tasks.shutdown().await;
}

fn install_secret(state: &ServerState, key: &str, value: &str) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), value.to_owned());
    let live = live_with_reader(Arc::clone(&reader), None, Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    reader
}

#[rstest]
#[case::live("openai/gpt-4o", "", "", "Bearer managed-key")]
#[case::global("openai/gpt-4o", "api_key: global-key", "", "Bearer global-key")]
#[case::prefixed(
    "openai/gpt-4o",
    "api_key: global-key",
    ", api_key: configured-key",
    "Bearer configured-key"
)]
#[case::bare(
    "gpt-4o",
    "api_key: global-key",
    ", api_key: configured-key",
    "Bearer global-key"
)]
#[case::bare_live("gpt-4o", "", ", api_key: configured-key", "Bearer managed-key")]
#[tokio::test]
async fn walk_openai_credentials(
    #[case] model: &str,
    #[case] global: &str,
    #[case] params: &str,
    #[case] expected: &str,
) {
    let mut tasks = JoinSet::new();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = upstream.local_addr().unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
litellm_settings: {{{global}}}
model_list:
  - model_name: primary
    litellm_params: {{model: {model}, api_base: http://{address}/v1{params}}}"
    );
    let lookup = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "stale-key".to_owned())]);
    let state = state_from(&source, &lookup);
    let first = state.executor.deployments.first().unwrap();
    assert!(first.api_key.is_some());
    let _reader = install_secret(&state, "OPENAI_API_KEY", "managed-key");
    let mut client = start_primary(state, &mut tasks).await;
    let (stream, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
    let mut captured = None;
    let mut backend = accept_hdr_async(stream, CaptureRequest(&mut captured))
        .await
        .unwrap();
    assert_eq!(
        captured.unwrap().headers().get("authorization").unwrap(),
        expected
    );
    let _first = receive(&mut backend).await;
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

#[tokio::test]
async fn walk_backend_message_limit() {
    let mut tasks = JoinSet::new();
    let Session {
        stream, mut client, ..
    } = open(&mut tasks, OPENAI, Some(0)).await;
    let mut backend = accept_async(stream).await.unwrap();
    let _first = receive(&mut backend).await;
    let exact = Message::text("a".repeat(1024));
    backend.send(exact.clone()).await.unwrap();
    assert_eq!(receive(&mut client).await, exact);
    backend.send(Message::text("b".repeat(1025))).await.unwrap();
    timeout(Duration::from_secs(1), client.next())
        .await
        .unwrap_err();
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

struct OneTurn {
    input: Mutex<VecDeque<String>>,
    received: Notify,
    frames: Mutex<Vec<String>>,
}

#[async_trait]
impl Socket for OneTurn {
    async fn receive(&self) -> Result<String, SocketError> {
        if let Some(text) = self.input.lock().unwrap().pop_front() {
            return Ok(text);
        }
        self.received.notified().await;
        Err(SocketError::Disconnected)
    }
    async fn send(&self, text: &str) -> Result<(), SocketError> {
        self.frames.lock().unwrap().push(text.to_owned());
        self.received.notify_one();
        Ok(())
    }
    async fn close(&self, code: u16, reason: &str) {
        panic!("unexpected close {code} {reason}")
    }
}

#[tokio::test]
async fn walk_returned_failure() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = server(&format!("http://{}", upstream.local_addr().unwrap()));
    let record = Records::default();
    install_hooks_service(&state.shared.proxy_logging, Arc::new(record.clone()));
    let live = gateway(&state, pre_call_step(&state), Router::new());
    let socket = frames(&[FLAT]);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let request = Request::get(PATH).body(()).unwrap();
    let session = live.session(
        Arc::<OneTurn>::clone(&socket),
        request.into_parts().0,
        key,
        Some("gpt-4o".to_owned()),
    );
    let provider = async {
        let (stream, _) = upstream.accept().await.unwrap();
        let mut backend = accept_async(stream).await.unwrap();
        let _first = receive(&mut backend).await;
        backend.send(Message::text(FAIL)).await.unwrap();
        let _closed = backend.next().await;
    };
    timeout(LIMIT, join(Box::pin(session), provider))
        .await
        .unwrap();
    assert_eq!(*socket.frames.lock().unwrap(), [FAIL]);
    let logs = record.0.lock().unwrap();
    let [mapped] = logs.as_slice() else {
        panic!("expected one failure hook, got {logs:?}")
    };
    assert!(
        mapped.contains("hook: ") && mapped.contains("400") && mapped.contains("bad input"),
        "{mapped}"
    );
}

fn frames(input: &[&str]) -> Arc<OneTurn> {
    Arc::new(OneTurn {
        input: Mutex::new(input.iter().map(|message| (*message).to_owned()).collect()),
        received: Notify::new(),
        frames: Mutex::new(Vec::new()),
    })
}

const COMPLETED: &str = r#"{"type":"response.completed","response":{"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}"#;
const DETAILS: &str = r#"{"type":"response.completed","response":{"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30,"input_tokens_details":{"cached_tokens":4},"output_tokens_details":{"reasoning_tokens":2},"audio_seconds":7}}}"#;
const FAILED: &str = r#"{"type":"response.failed","response":{"error":{"type":"invalid_request_error","message":"bad input"}}}"#;

#[rstest]
#[case::success(false, "successful_api_call")]
#[case::failure(true, "failed_api_call")]
#[tokio::test]
async fn walk_native_logging(#[case] fail: bool, #[case] event: &str) {
    let mut tasks = JoinSet::new();
    let session = open(&mut tasks, OPENAI, Some(0)).await;
    let (state, stream, mut client) = (session.state, session.stream, session.client);
    let attempt = active(&state);
    assert_pre_call(&attempt);
    let mut backend = accept_async(stream).await.unwrap();
    let _frame = receive(&mut backend).await;
    backend
        .send(Message::text(if fail { DETAILS } else { COMPLETED }))
        .await
        .unwrap();
    let _done = receive(&mut client).await;
    if fail {
        backend.send(Message::text(FAILED)).await.unwrap();
        let _failure = receive(&mut client).await;
    }
    backend.close(None).await.unwrap();
    let expected = Json::Text(event.to_owned());
    timeout(LIMIT, async {
        while attempt
            .call
            .logging
            .read(&mut |log| log.model_call_details.get("log_event_type") == Some(&expected))
            != Some(true)
        {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    client.close(None).await.unwrap();
    completed(&state, "openai/gpt-4o", 1).await;
    tasks.shutdown().await;
    assert!(attempt.call.logging.slot.lock().unwrap().is_none());
    let logged = attempt.call.state.lock().unwrap();
    assert_logged(&logged.model_call_details, event, fail);
}

fn assert_logged(details: &JsonObject, event: &str, fail: bool) {
    assert_eq!(
        details.get("log_event_type"),
        Some(&Json::Text(event.to_owned()))
    );
    assert!(matches!(details.get("messages"), Some(Json::List(input)) if !input.is_empty()));
    if fail {
        let Some(Json::Object(usage)) = details.get("combined_usage_object") else {
            panic!("no partial usage")
        };
        assert_eq!(
            usage.get("total_tokens"),
            Some(&Json::Number(Number::from(30_i64)))
        );
        assert_count(usage, "audio_seconds", 7);
        assert_detail(usage, "prompt_tokens_details", "cached_tokens", 4);
        assert_detail(usage, "completion_tokens_details", "reasoning_tokens", 2);
        assert_eq!(
            details.get("has_logged_async_failure"),
            Some(&Json::Bool(true))
        );
    } else {
        assert_price(details, Decimal::new(15, 5));
    }
}

fn assert_detail(usage: &JsonObject, key: &str, counter: &str, expected: i64) {
    let Some(Json::Object(tokens)) = usage.get(key) else {
        panic!("missing {key}")
    };
    assert_count(tokens, counter, expected);
}

fn assert_count(fields: &JsonObject, key: &str, count: i64) {
    assert_eq!(fields.get(key), Some(&Json::Number(Number::from(count))));
}

fn assert_price(details: &JsonObject, expected: Decimal) {
    let Some(Json::Number(cost)) = details.get("response_cost") else {
        panic!("missing response cost")
    };
    assert_eq!(Decimal::from_str(&cost.to_string()).unwrap(), expected);
}

fn active(state: &ServerState) -> Arc<ResponsesAttempt> {
    let calls = state.shared.router_calls.get().unwrap();
    let sessions = calls.websockets.responses.files.lock().unwrap();
    Arc::clone(sessions.values().next().unwrap())
}

async fn complete_turn(
    backend: &mut WebSocketStream<TcpStream>,
    client: &mut Client,
    input: &mut Receiver<CallbackEvent>,
    tier: &str,
) {
    let _frame = receive(backend).await;
    assert_eq!(input.try_recv().unwrap().phase, CallbackPhase::Input);
    let turn = COMPLETED.replace(
        r#""usage":"#,
        &format!(r#""service_tier":"{tier}","usage":"#),
    );
    backend.send(Message::text(turn)).await.unwrap();
    let _reply = receive(client).await;
}

#[rstest]
#[case::flex_then_priority("flex", "priority")]
#[case::priority_then_flex("priority", "flex")]
#[tokio::test]
async fn walk_tiered_partial_cost(#[case] first: &str, #[case] second: &str) {
    let mut tasks = JoinSet::new();
    let params = OPENAI.replace("gpt-4o", "gpt-5");
    let Session {
        state,
        stream,
        mut client,
        mut input,
        ..
    } = open(&mut tasks, &params, Some(0)).await;
    let attempt = active(&state);
    assert_eq!(input.try_recv().unwrap().phase, CallbackPhase::Input);
    let mut backend = accept_async(stream).await.unwrap();
    complete_turn(&mut backend, &mut client, &mut input, first).await;
    client.send(Message::text(FIRST)).await.unwrap();
    complete_turn(&mut backend, &mut client, &mut input, second).await;
    client.send(Message::text(FIRST)).await.unwrap();
    let _third = receive(&mut backend).await;
    assert_eq!(input.try_recv().unwrap().phase, CallbackPhase::Input);
    backend.send(Message::text(FAILED)).await.unwrap();
    let _error = receive(&mut client).await;
    client.close(None).await.unwrap();
    completed(&state, "openai/gpt-5", 1).await;
    tasks.shutdown().await;
    let logged = attempt.call.state.lock().unwrap();
    // GPT-5 charges $0.0000625 for the flex turn and $0.00025 for priority.
    assert_price(&logged.model_call_details, Decimal::new(3125, 7));
}

#[tokio::test]
async fn walk_quota_rejects_later_create() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = server(&format!("http://{}", upstream.local_addr().unwrap()));
    install_quota(&state);
    let live = gateway(&state, pre_call_step(&state), Router::new());
    let first = r#"{"type":"response.create","model":"gpt-4o","input":"a","max_output_tokens":3}"#;
    let socket = frames(&[first, first]);
    let fields = serde_json::from_str(
        r#"{"project_id":"proj-1","project_metadata":{"model_otpm_limit":{"gpt-4o":5}}}"#,
    )
    .unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let request = Request::get(PATH).body(()).unwrap();
    let session = live.session(
        Arc::<OneTurn>::clone(&socket),
        request.into_parts().0,
        key,
        Some("gpt-4o".to_owned()),
    );
    let provider = async {
        let (stream, _) = upstream.accept().await.unwrap();
        let mut backend = accept_async(stream).await.unwrap();
        let frame = receive(&mut backend).await;
        let actual: JsonObject = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        let expected: JsonObject = serde_json::from_str(first).unwrap();
        assert_eq!(actual, expected);
        assert!(matches!(receive(&mut backend).await, Message::Close(_)));
    };
    timeout(LIMIT, join(Box::pin(session), provider))
        .await
        .unwrap();
    let observed = socket.frames.lock().unwrap();
    let [error] = observed.as_slice() else {
        panic!("expected rejection, saw {observed:?}")
    };
    assert!(error.contains("rate_limit_exceeded") && error.contains("model_per_project_otpm"));
}

#[rstest]
#[case::unmask(false)]
#[case::remask(true)]
#[tokio::test]
async fn walk_masked_output(#[case] apply_to_output: bool) {
    let mut tasks = JoinSet::new();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let guard = presidio(&mut tasks).await;
    let state = masked_state(upstream.local_addr().unwrap(), guard, apply_to_output).await;
    let app = router(state, Router::new(), Router::new());
    let mut client = connect("/v1/responses?model=gpt-4o", app, &mut tasks, "beta").await;
    client.send(Message::text(FIRST)).await.unwrap();
    let (stream, _) = timeout(LIMIT, upstream.accept()).await.unwrap().unwrap();
    let mut backend = accept_async(stream).await.unwrap();
    let frame = receive(&mut backend).await;
    let input: JsonObject = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(
        input.get("input"),
        Some(&Json::Text("<PERSON_1>".to_owned()))
    );
    backend
        .send(Message::text(
            r#"{"type":"response.output_text.delta","delta":"<PERSON_1>"}"#,
        ))
        .await
        .unwrap();
    backend.send(Message::text(r#"{"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"<PERSON_1>"}]}]}}"#)).await.unwrap();
    if !apply_to_output {
        let delta = receive(&mut client).await;
        assert!(delta.to_text().unwrap().contains("hello"));
    }
    let frame_done = receive(&mut client).await;
    let done = frame_done.to_text().unwrap();
    assert!(
        done.contains("response.completed") && !done.contains("<PERSON_1>"),
        "{done}"
    );
    assert_eq!(done.contains("MASKED"), apply_to_output);
    assert_eq!(done.contains("hello"), !apply_to_output);
    client.close(None).await.unwrap();
    tasks.shutdown().await;
}

async fn presidio(tasks: &mut JoinSet<()>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/analyze",
            post(|| async {
                (
                    [(CONTENT_TYPE, "application/json")],
                    r#"[{"entity_type":"PERSON","start":0,"end":5,"score":1.0}]"#,
                )
            }),
        )
        .route(
            "/anonymize",
            post(|| async {
                (
                    [(CONTENT_TYPE, "application/json")],
                    r#"{"text":"MASKED","items":[]}"#,
                )
            }),
        );
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    address
}

async fn masked_state(base: SocketAddr, guard: SocketAddr, output: bool) -> Arc<ServerState> {
    let source = format!(
        "general_settings: {{master_key: sk-fixed}}
model_list:
  - model_name: gpt-4o
    litellm_params: {{model: openai/gpt-4o, api_base: http://{base}, api_key: sk-provider}}
litellm_settings:
  callbacks: [presidio]
callback_settings:
  presidio:
    presidio_analyzer_api_base: http://{guard}
    presidio_anonymizer_api_base: http://{guard}
    output_parse_pii: true
    apply_to_output: {output}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_in(&config, BTreeMap::new());
    assert!(install_router(&state, false));
    let hooks = booted(&state).await.unwrap();
    for (_, callback) in hooks {
        state
            .shared
            .proxy_logging
            .callbacks
            .write()
            .unwrap()
            .push(CallbackEntry::Built(callback));
    }
    state
}

fn install_quota(state: &ServerState) {
    let fake = fake_limiter();
    let factory = V3LimiterCallbacks {
        batch_store: fake.batch_store,
        window_size: 60,
    };
    let set = LimiterHookSet::assemble(&factory, fake.hook, Arc::new(RequestStashes::default()));
    state.shared.proxy_logging.install_limiter(set).unwrap();
}

fn assert_pre_call(attempt: &ResponsesAttempt) {
    let before = attempt
        .call
        .logging
        .read(&mut |state| state.model_call_details.get("additional_args").cloned());
    let Some(Some(Json::Object(args))) = before else {
        panic!("missing native pre-call")
    };
    assert_eq!(
        args.get("complete_input_dict"),
        Some(&Json::Object(JsonObject::from([(
            "mode".to_owned(),
            Json::Text("responses_websocket".to_owned()),
        )])))
    );
}

#[tokio::test]
async fn walk_routed_input_once() {
    let state = server("https://provider.test");
    let row = state.executor.deployments.first().unwrap();
    let args: JsonObject = serde_json::from_str(
        r#"{
        "input":"routed", "previous_response_id":"private",
        "first_message":"{\"type\":\"response.create\",\"response\":{\"input\":\"original\"}}",
        "metadata":{"proxy":"private"}, "websocket":"handoff",
        "instructions":"default"
    }"#,
    )
    .unwrap();
    let plan = prepare(&state, row, &args, "openai", "gpt-4o".to_owned())
        .await
        .unwrap();
    let actual: Json = serde_json::from_str(&plan.first).unwrap();
    let expected: Json =
        serde_json::from_str(r#"{"type":"response.create","response":{"input":"routed"}}"#)
            .unwrap();
    assert_eq!(actual, expected);
    let defaults = plan.defaults.unwrap();
    assert_eq!(
        defaults.fill_missing,
        BTreeMap::from([("instructions".to_owned(), Json::Text("default".to_owned()))])
    );
    assert!(defaults.overrides.is_empty());
}
