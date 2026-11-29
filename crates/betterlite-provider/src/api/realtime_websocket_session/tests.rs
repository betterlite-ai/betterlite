#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use betterlite_bedrock::realtime_events::client::RealtimeClientWebSocket as _;
use betterlite_config::sections::bedrock_settings::{AwsSettings, SessionTagValue};
use betterlite_config::tls::Verification;
use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::realtime_backend_transport::dial::RealtimeSsl;
use betterlite_core::api::realtime_backend_transport::error::{ClientCloseError, DialError};
use betterlite_core::api::realtime_backend_transport::protocol::{
    ClientHandle, RealtimeClientSocket,
};
use betterlite_core::api::realtime_connect::{
    AzureAdTokenRequest, Branch, ConnectionQuery, RealtimeConnectDispatch, RealtimeConnectError,
    RealtimeConnectParams, RealtimeConnection,
};
use betterlite_core::api::realtime_connection_plan::azure::AzureAdTokens;
use betterlite_core::api::realtime_connection_plan::vertex::VertexTokenSource;
use betterlite_core::api::realtime_contracts::config::{BaseRealtimeConfig as _, Environment};
use betterlite_core::api::realtime_contracts::error::{HeaderMap, WebSocketError};
use betterlite_core::api::realtime_contracts::events::RealtimeResponseTransformInput;
use betterlite_core::api::realtime_contracts::transport::{
    RealtimeBackend as _, RealtimeMessage, WebSocketScope,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::realtime::normalizer::RealtimeEventNormalizer;
use betterlite_openai::realtime::url::QueryParams;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;
use futures_util::future::{Either, select};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::bedrock::BedrockSocket;
use super::direct::connector_query;
use super::direct_state::settle_relay;
use super::noprovider::{NoProvider, NoProviderBackend};
use super::plan::XaiNormalizer;
use super::session::transport_query;
use crate::api::realtime_websocket_session::dispatch::ProviderRealtimeDispatch;
use crate::api::realtime_websocket_session::error::RealtimeSessionError;

use self::support::{
    Behaviour, DialObservation, FailingDialer, Fixture, RecordingDialer, ReplySocket,
    SESSION_CREATED, ScriptedDialer, Server, SocketLog, TEST_TIMEOUT, TestConfig, TestConfigs,
    TestRefresh, TestSources, TestTokens, VertexObservation, args, connect_params, header, run,
    run_until, silent_client, wait_for_attempts,
};

const API_KEY: &str = "sk-abcdefghijklmnop";
const MODEL: &str = "gpt-4o-realtime-preview";
const XAI_ITEM: &str = r#"{"type":"conversation.item.added","item":{"id":"item_1","type":"message","role":"tool","content":[]}}"#;
const XAI_REPAIRED: &str = r#"{"type":"conversation.item.added","item":{"id":"item_1","type":"message","role":"assistant","content":[]}}"#;
const REFUSAL_REASON: &str = "Upstream realtime handshake rejected with HTTP 401";
const REFUSAL_EVENT: &str = r#"{"type":"error","error":{"type":"server_error","message":"Upstream realtime handshake rejected with HTTP 401"}}"#;
const AZURE_EVENT: &str =
    r#"{"type":"error","error":{"type":"server_error","message":"Internal server error"}}"#;
const RETRY_EVENT: &str = r#"{"type":"error","error":{"type":"server_error","message":""}}"#;
const NO_PROVIDER: &str = "the direct realtime session has no provider config";
const NO_BACKEND: &str = "the direct realtime session has no provider backend";

#[tokio::test]
async fn openai_plan_connects_once_and_relays_session_created() {
    let server = Server::start(Behaviour::Frames(vec![String::from(SESSION_CREATED)])).await;
    let recorder = Arc::new(RecordingDialer::default());
    let scope = WebSocketScope {
        headers: vec![(String::from("openai-beta"), String::from("realtime=v1"))],
    };
    let fixture = Fixture::new(Arc::clone(&recorder), String::new(), scope);
    let api_base = server.http_base();
    let connection = RealtimeConnection {
        args: args(MODEL, Some(&api_base), Some(API_KEY)),
        branch: Branch::OpenAi,
    };
    run_until(&fixture, run(connection, &fixture), wait_changed(&fixture)).await;
    assert_eq!(server.finish().await, (1000_u16, String::new()));
    let seen = observations(&recorder);
    assert_eq!(seen.len(), 1);
    assert_openai_dial(seen.first().expect("one dial"), &server);
    drop(seen);
    let log = socket_log(&fixture);
    assert_eq!(log.sent, vec![String::from(SESSION_CREATED)]);
    assert!(log.closes.is_empty());
    drop(log);
    assert_openai_preview(&fixture, &server);
}

#[tokio::test]
async fn openai_handshake_refusal_closes_after_one_attempt() {
    let server = Server::start(Behaviour::Refuse(401)).await;
    let recorder = Arc::new(RecordingDialer::default());
    let fixture = Fixture::new(
        Arc::clone(&recorder),
        String::new(),
        WebSocketScope::default(),
    );
    let api_base = server.http_base();
    let connection = RealtimeConnection {
        args: args(MODEL, Some(&api_base), Some(API_KEY)),
        branch: Branch::OpenAi,
    };
    timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the refused session did not end")
        .expect("the refused session failed");
    assert_eq!(attempts(&recorder), 1);
    let log = socket_log(&fixture);
    assert_eq!(log.sent, vec![String::from(REFUSAL_EVENT)]);
    assert_eq!(
        log.closes,
        vec![(1008_u16, Some(String::from(REFUSAL_REASON)))]
    );
}

#[tokio::test]
async fn openai_connect_error_closes_1011_without_an_event() {
    let failing = Arc::new(FailingDialer {
        error: DialError::Os {
            message: format!("the backend refused {API_KEY}"),
        },
        attempts: AtomicUsize::new(0),
    });
    let fixture = Fixture::new(
        Arc::clone(&failing),
        String::new(),
        WebSocketScope::default(),
    );
    let connection = RealtimeConnection {
        args: args(MODEL, Some("http://127.0.0.1:9"), Some(API_KEY)),
        branch: Branch::OpenAi,
    };
    timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the failed session did not end")
        .expect("the failed session failed");
    assert_eq!(failing.attempts.load(Ordering::SeqCst), 1);
    let log = socket_log(&fixture);
    assert!(log.sent.is_empty());
    assert_eq!(
        log.closes,
        vec![(
            1011_u16,
            Some(String::from(
                "Internal server error: the backend refused REDACTED"
            ))
        )]
    );
}

#[tokio::test]
async fn openai_plan_error_returns_before_any_client_write() {
    let recorder = Arc::new(RecordingDialer::default());
    let fixture = Fixture::new(
        Arc::clone(&recorder),
        String::new(),
        WebSocketScope::default(),
    );
    let connection = RealtimeConnection {
        args: args(MODEL, Some("http://127.0.0.1:9"), None),
        branch: Branch::OpenAi,
    };
    let error = timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the plan error returns")
        .expect_err("a missing api key is a plan error");
    assert!(matches!(error, RealtimeSessionError::OpenAi(_)));
    assert_eq!(attempts(&recorder), 0);
    let log = socket_log(&fixture);
    assert!(log.sent.is_empty());
    assert!(log.closes.is_empty());
    drop(log);
}

#[tokio::test]
async fn azure_connect_error_sends_the_server_error_event_then_closes() {
    let failing = Arc::new(FailingDialer {
        error: DialError::Os {
            message: String::from("the socket refused"),
        },
        attempts: AtomicUsize::new(0),
    });
    let fixture = Fixture::new(
        Arc::clone(&failing),
        String::new(),
        WebSocketScope::default(),
    );
    let connection = RealtimeConnection {
        args: args(
            "my-deployment",
            Some("https://example.openai.azure.com"),
            Some(API_KEY),
        ),
        branch: Branch::Azure {
            api_version: String::from("2024-10-01-preview"),
            protocol: String::from("ga"),
            azure_ad_token: None,
        },
    };
    timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the failed session did not end")
        .expect("the failed session failed");
    let log = socket_log(&fixture);
    assert_eq!(log.sent, vec![String::from(AZURE_EVENT)]);
    assert_eq!(
        log.closes,
        vec![(1011_u16, Some(String::from("Internal server error")))]
    );
}

#[tokio::test]
async fn azure_plan_dials_the_version_protocol_and_api_key_it_was_given() {
    // the Azure handler hands websockets the shared TLS context even for a plaintext base, so the plan meets a scripted backend here
    let dialer = Arc::new(ScriptedDialer {
        observations: Mutex::new(Vec::new()),
        frames: Mutex::new(vec![String::from(SESSION_CREATED)]),
    });
    let fixture = Fixture::new(
        Arc::clone(&dialer),
        String::new(),
        WebSocketScope::default(),
    );
    let connection = RealtimeConnection {
        args: args(
            MODEL,
            Some("https://example.openai.azure.com"),
            Some(API_KEY),
        ),
        branch: Branch::Azure {
            api_version: String::from("2024-10-01-preview"),
            protocol: String::from("beta"),
            azure_ad_token: None,
        },
    };
    timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the scripted session did not end")
        .expect("the scripted session failed");
    let seen = dialer
        .observations
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_azure_dial(seen.first().expect("one dial"));
    drop(seen);
    assert_azure_close(&fixture);
}

#[tokio::test]
async fn xai_events_pass_the_normalizer() {
    let frames = vec![String::from(r#"{"type":"ping"}"#), String::from(XAI_ITEM)];
    let server = Server::start(Behaviour::Frames(frames)).await;
    let recorder = Arc::new(RecordingDialer::default());
    let fixture = Fixture::new(
        Arc::clone(&recorder),
        String::new(),
        WebSocketScope::default(),
    );
    let api_base = server.http_base();
    let connection = RealtimeConnection {
        args: args("grok-2-realtime", Some(&api_base), Some(API_KEY)),
        branch: Branch::Xai,
    };
    run_until(&fixture, run(connection, &fixture), wait_changed(&fixture)).await;
    assert_eq!(server.finish().await, (1000_u16, String::new()));
    let seen = observations(&recorder);
    let observed = seen.first().expect("one dial");
    assert_eq!(
        observed.url,
        format!("{}/v1/realtime?model=grok-2-realtime", server.ws_base())
    );
    assert_eq!(
        header(&observed.headers, "Authorization"),
        format!("Bearer {API_KEY}")
    );
    assert!(!observed.headers.contains_key("OpenAI-Beta"));
    drop(seen);
    let log = socket_log(&fixture);
    assert_eq!(log.sent, vec![String::from(XAI_REPAIRED)]);
}

#[test]
fn xai_session_updates_default_create_response() {
    let normalizer = XaiNormalizer(Mutex::new(XaiRealtimeNormalizer::default()));
    let update = Json::Object(IndexMap::from([(
        String::from("turn_detection"),
        Json::Object(IndexMap::from([(
            String::from("type"),
            Json::Text(String::from("server_vad")),
        )])),
    )]));
    let patched = RealtimeEventNormalizer::patch_outgoing_session(&normalizer, update);
    assert_eq!(
        patched,
        Json::Object(IndexMap::from([(
            String::from("turn_detection"),
            Json::Object(IndexMap::from([
                (String::from("type"), Json::Text(String::from("server_vad"))),
                (String::from("create_response"), Json::Bool(true)),
            ])),
        )]))
    );
}

#[tokio::test]
async fn provider_config_branch_retries_the_handshake_three_times() {
    let failing = Arc::new(FailingDialer {
        error: DialError::Timeout {
            message: String::new(),
        },
        attempts: AtomicUsize::new(0),
    });
    let fixture = Fixture::new(
        Arc::clone(&failing),
        String::from("ws://127.0.0.1:9/realtime"),
        WebSocketScope::default(),
    );
    let connection = RealtimeConnection {
        args: args("test-model", None, Some(API_KEY)),
        branch: Branch::ProviderConfig {
            config: Arc::clone(&fixture.configs.config),
            tag: RealtimeConfigTag::Gemini,
        },
    };
    timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the failed session did not end")
        .expect("the failed session failed");
    assert_eq!(failing.attempts.load(Ordering::SeqCst), 3);
    let log = socket_log(&fixture);
    assert_eq!(log.sent, vec![String::from(RETRY_EVENT)]);
    assert_eq!(
        log.closes,
        vec![(1011_u16, Some(String::from("Internal server error: ")))]
    );
}

#[tokio::test]
async fn vertex_branch_hands_the_port_its_request_and_runs_the_config() {
    let server = Server::start(Behaviour::Frames(Vec::new())).await;
    let recorder = Arc::new(RecordingDialer::default());
    let config_url = format!("{}/vertex", server.ws_base());
    let mut fixture = Fixture::new(
        Arc::clone(&recorder),
        config_url.clone(),
        WebSocketScope::default(),
    );
    // the plaintext test server takes the ws handshake only when the proxy verifies no certificate, as SSL_VERIFY=false does
    fixture.verification = Verification::Disabled;
    let connection = RealtimeConnection {
        args: args("gemini-live-2.5-flash", None, Some(API_KEY)),
        branch: Branch::Vertex {
            access_token: SecretString::from("vertex-token"),
            refresh: Arc::new(TestRefresh),
            project: String::from("project-1"),
            location: Some(String::from("us-central1")),
        },
    };
    run_until(
        &fixture,
        run(connection, &fixture),
        wait_for_attempts(&recorder, 1),
    )
    .await;
    assert_eq!(server.finish().await, (1000_u16, String::new()));
    let requests = vertex_requests(&fixture.configs);
    assert_eq!(requests.len(), 1);
    let first = requests.first().expect("the port request");
    assert_eq!(first.model, "gemini-live-2.5-flash");
    assert_eq!(first.access_token, "vertex-token");
    assert_eq!(first.project, "project-1");
    assert_eq!(first.location.as_deref(), Some("us-central1"));
    drop(requests);
    assert_eq!(seen_api_keys(&fixture.configs.config), vec![None]);
    let seen = observations(&recorder);
    assert_eq!(seen.first().expect("one dial").url, config_url);
}

#[tokio::test]
async fn vertex_port_error_reaches_the_caller_before_any_client_write() {
    let recorder = Arc::new(RecordingDialer::default());
    let mut fixture = Fixture::new(
        Arc::clone(&recorder),
        String::new(),
        WebSocketScope::default(),
    );
    fixture.configs.fail_vertex = true;
    let connection = RealtimeConnection {
        args: args("gemini-live-2.5-flash", None, None),
        branch: Branch::Vertex {
            access_token: SecretString::from("vertex-token"),
            refresh: Arc::new(TestRefresh),
            project: String::new(),
            location: None,
        },
    };
    let error = timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the refused session did not end")
        .expect_err("the port error did not reach the caller");
    assert!(matches!(error, RealtimeSessionError::Vertex(_)));
    assert_eq!(attempts(&recorder), 0);
    let log = socket_log(&fixture);
    assert!(log.sent.is_empty());
    assert!(log.closes.is_empty());
    drop(log);
}

#[tokio::test]
async fn bedrock_branch_reaches_the_runtime_with_the_params_region() {
    let recorder = Arc::new(RecordingDialer::default());
    let fixture = Fixture::new(
        Arc::clone(&recorder),
        String::new(),
        WebSocketScope::default(),
    );
    let params = RealtimeConnectParams {
        aws_region_name: Some(String::from("us-west-2")),
        ..connect_params()
    };
    let connection = RealtimeConnection {
        args: args("amazon.nova-sonic-v1:0", None, None),
        branch: Branch::Bedrock(Box::new(params)),
    };
    let error = timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the bedrock session did not end")
        .expect_err("the runtime does not connect");
    assert!(matches!(error, RealtimeSessionError::Session(_)));
    assert_eq!(fixture.runtime.regions(), vec![String::from("us-west-2")]);
    assert_eq!(fixture.resolver.regions(), vec![String::from("us-west-2")]);
    assert_eq!(attempts(&recorder), 0);
}

#[test]
fn azure_ad_token_returns_the_request_token() {
    let configs = Arc::new(TestConfigs::new(String::new()));
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::clone(&configs),
        tokens: Arc::new(TestTokens),
        sources: TestSources,
        environment: BTreeMap::new(),
        refresh_enabled: false,
    };
    let params = RealtimeConnectParams::default();
    let token = SecretString::from("explicit-azure-token");
    let request = AzureAdTokenRequest {
        azure_ad_token: Some(&token),
        params: &params,
    };
    let answer = RealtimeConnectDispatch::azure_ad_token(&dispatch, request)
        .expect("the explicit token is used as it is");
    assert_eq!(
        answer.map(|value| value.expose_secret().to_owned()),
        Some(String::from("explicit-azure-token"))
    );
}

#[test]
fn a_failed_azure_ad_token_becomes_a_token_error() {
    let configs = Arc::new(TestConfigs::new(String::new()));
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::clone(&configs),
        tokens: Arc::new(TestTokens),
        sources: TestSources,
        environment: BTreeMap::new(),
        refresh_enabled: false,
    };
    let params = RealtimeConnectParams {
        tenant_id: Some(String::from("tenant")),
        client_id: Some(String::from("client")),
        client_secret: Some(SecretString::from("secret")),
        ..connect_params()
    };
    let request = AzureAdTokenRequest {
        azure_ad_token: None,
        params: &params,
    };
    let error = RealtimeConnectDispatch::azure_ad_token(&dispatch, request)
        .expect_err("the test sources cannot mint a client secret token");
    assert!(
        matches!(&error, RealtimeConnectError::Token(_)),
        "a source failure is a token error: {error:?}"
    );
    assert_eq!(error.to_string(), "the test has no client secret source");
}

#[test]
fn provider_config_asks_the_configs_port() {
    let configs = Arc::new(TestConfigs::new(String::new()));
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::clone(&configs),
        tokens: Arc::new(TestTokens),
        sources: TestSources,
        environment: BTreeMap::new(),
        refresh_enabled: false,
    };
    let selected = RealtimeConnectDispatch::provider_config(&dispatch, RealtimeConfigTag::Gemini)
        .expect("the configs port answers every tag");
    assert!(Arc::ptr_eq(&selected, &configs.config));
}

#[test]
fn the_health_probe_reads_the_explicit_azure_token() {
    let configs = Arc::new(TestConfigs::new(String::new()));
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::clone(&configs),
        tokens: Arc::new(TestTokens),
        sources: TestSources,
        environment: BTreeMap::new(),
        refresh_enabled: false,
    };
    let params: JsonObject = IndexMap::from([(
        String::from("azure_ad_token"),
        Json::Text(String::from("probe-token")),
    )]);
    let answer =
        AzureAdTokens::token(&dispatch, &params).expect("the probe token is used as it is");
    assert_eq!(
        answer.map(|value| value.expose_secret().to_owned()),
        Some(String::from("probe-token"))
    );
}

#[test]
fn vertex_access_tokens_answer_the_dispatch_tokens() {
    let configs = Arc::new(TestConfigs::new(String::new()));
    let tokens: Arc<VertexTokenSource> = Arc::new(TestTokens);
    let dispatch = ProviderRealtimeDispatch {
        configs: Arc::clone(&configs),
        tokens: Arc::clone(&tokens),
        sources: TestSources,
        environment: BTreeMap::new(),
        refresh_enabled: false,
    };
    let answer = RealtimeConnectDispatch::vertex_access_tokens(&dispatch)
        .expect("the dispatch answers the token source it was built with");
    assert!(Arc::ptr_eq(&answer, &tokens));
}

#[tokio::test]
async fn noprovider_rejects_environment_and_request_transforms() {
    let headers = HeaderMap::new();
    let environment = Environment {
        headers: &headers,
        model: MODEL,
        api_key: None,
    };
    let provider = NoProvider;
    assert_eq!(
        provider
            .validate_environment(&environment)
            .expect_err("no headers")
            .to_string(),
        NO_PROVIDER
    );
    assert_eq!(
        provider
            .transform_realtime_request("{}", MODEL, None)
            .expect_err("no request transform")
            .to_string(),
        NO_PROVIDER
    );
}

#[tokio::test]
async fn noprovider_rejects_response_transforms_and_backend_calls() {
    let provider = NoProvider;
    let input = RealtimeResponseTransformInput {
        session_configuration_request: None,
        current_output_item_id: None,
        current_response_id: None,
        current_delta_chunks: None,
        current_item_chunks: None,
        current_conversation_id: None,
        current_delta_type: None,
    };
    let message = RealtimeMessage::Text(String::from("{}"));
    let refused = provider
        .transform_realtime_response(&message, MODEL, &input)
        .expect_err("no response transform")
        .to_string();
    assert_eq!(refused, NO_PROVIDER);
    let mut backend = NoProviderBackend;
    let answers = vec![
        backend
            .send(message)
            .await
            .expect_err("no backend")
            .to_string(),
        backend
            .recv(None)
            .await
            .expect_err("no backend")
            .to_string(),
        backend.close().await.expect_err("no backend").to_string(),
    ];
    assert_eq!(answers, vec![String::from(NO_BACKEND); 3]);
}

#[test]
fn a_close_failure_replaces_the_relay_outcome() {
    let relayed: Result<(), RealtimeSessionError> =
        Err(RealtimeSessionError::Client(WebSocketError {
            message: String::from("the relay broke"),
        }));
    let error = settle_relay(relayed, Ok(())).expect_err("the relay error reaches the caller");
    assert!(matches!(error, RealtimeSessionError::Session(_)));
    assert_eq!(error.to_string(), "the relay broke");
    let closed = settle_relay::<RealtimeSessionError>(
        Ok(()),
        Err(RealtimeSessionError::Close(ClientCloseError::Other {
            message: String::from("the close broke"),
        })),
    );
    assert_eq!(
        closed.expect_err("the close error wins").to_string(),
        "the close broke"
    );
}

#[test]
fn transport_queries_keep_their_string_map() {
    let query = IndexMap::from([(String::from("alt"), String::from("sse"))]);
    let connector: QueryParams =
        IndexMap::from([(String::from("model"), Some(String::from("grok-2-realtime")))]);
    assert_eq!(
        transport_query(&ConnectionQuery::Transport(Some(query.clone()))),
        Some(&query)
    );
    assert_eq!(
        transport_query(&ConnectionQuery::Connector(Some(connector))),
        None
    );
    assert_eq!(transport_query(&ConnectionQuery::Omitted), None);
}

#[test]
fn connector_queries_keep_their_params() {
    let query: QueryParams =
        IndexMap::from([(String::from("model"), Some(String::from("grok-2-realtime")))]);
    let transport = IndexMap::from([(String::from("alt"), String::from("sse"))]);
    assert_eq!(
        connector_query(&ConnectionQuery::Connector(Some(query.clone()))),
        Some(&query)
    );
    assert_eq!(
        connector_query(&ConnectionQuery::Transport(Some(transport))),
        None
    );
    assert_eq!(connector_query(&ConnectionQuery::Omitted), None);
}

#[tokio::test]
async fn bedrock_auth_params_carry_the_branch_values() {
    let fixture = Fixture::new(
        Arc::new(RecordingDialer::default()),
        String::new(),
        WebSocketScope::default(),
    );
    let connection = RealtimeConnection {
        args: args("amazon.nova-sonic-v1:0", None, None),
        branch: Branch::Bedrock(Box::new(bedrock_auth_params())),
    };
    let error = timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the bedrock session did not end")
        .expect_err("the runtime does not connect");
    assert!(matches!(error, RealtimeSessionError::Session(_)));
    let settings = fixture
        .resolver
        .settings()
        .first()
        .cloned()
        .expect("the credential settings");
    assert_bedrock_settings(&settings);
}

#[tokio::test]
async fn bedrock_socket_reads_sends_and_closes_the_client_handle() {
    let log = Arc::new(Mutex::new(SocketLog::default()));
    let reply: Box<dyn RealtimeClientSocket> = Box::new(ReplySocket::new(
        Arc::clone(&log),
        vec![String::from(SESSION_CREATED)],
    ));
    let client = ClientHandle {
        socket: Arc::new(AsyncMutex::new(reply)),
        scope: WebSocketScope::default(),
    };
    let adapter = BedrockSocket {
        handle: client,
        writers: AtomicUsize::new(0),
        writer_arrived: Notify::new(),
    };
    assert_eq!(
        adapter.receive_text().await.expect("the frame"),
        SESSION_CREATED
    );
    let empty = adapter
        .receive_text()
        .await
        .expect_err("the socket has no second frame");
    assert_eq!(empty.message, "the test socket has no frames left");
    adapter
        .send_text(String::from("hello"))
        .await
        .expect("the send");
    // a writer that returned must not leave its count behind, or the next read never waits for a frame again
    assert_eq!(adapter.writers.load(Ordering::SeqCst), 0_usize);
    adapter.close(1000, Some(String::from("bye"))).await;
    assert_eq!(adapter.writers.load(Ordering::SeqCst), 0_usize);
    let seen = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(seen.sent, vec![String::from("hello")]);
    assert_eq!(seen.closes, vec![(1000_u16, Some(String::from("bye")))]);
}

#[tokio::test]
async fn bedrock_sends_while_the_client_is_silent() {
    let log = Arc::new(Mutex::new(SocketLog::default()));
    let adapter = BedrockSocket {
        handle: silent_client(Arc::clone(&log)),
        writers: AtomicUsize::new(0),
        writer_arrived: Notify::new(),
    };
    let mut read = Box::pin(adapter.receive_text());
    let mut send = Box::pin(adapter.send_text(String::from("the model spoke")));
    // the read goes first and stays pending on the silent socket; the send has to take the socket from it
    let outcome = timeout(TEST_TIMEOUT, select(&mut read, &mut send))
        .await
        .expect("the send waited for a client frame that never came");
    let Either::Right((delivered, _pending)) = outcome else {
        panic!("the client read answered before the send");
    };
    delivered.expect("the send");
    let seen = log.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(seen.sent, vec![String::from("the model spoke")]);
}

#[tokio::test]
async fn an_ignorable_close_failure_is_swallowed() {
    let fixture = refused_fixture(ClientCloseError::Runtime {
        message: String::from("Cannot call \"send\" once the WebSocket has already completed"),
    })
    .await;
    let connection = RealtimeConnection {
        args: args(MODEL, Some("http://127.0.0.1:9"), Some(API_KEY)),
        branch: Branch::OpenAi,
    };
    timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the failed session did not end")
        .expect("an already completed socket is ignored");
    let log = socket_log(&fixture);
    assert_eq!(
        log.closes,
        vec![(
            1011_u16,
            Some(String::from("Internal server error: the socket refused"))
        )]
    );
}

#[tokio::test]
async fn a_foreign_close_failure_keeps_its_class() {
    let fixture = refused_fixture(ClientCloseError::Runtime {
        message: String::from("the socket is gone"),
    })
    .await;
    let connection = RealtimeConnection {
        args: args(MODEL, Some("http://127.0.0.1:9"), Some(API_KEY)),
        branch: Branch::OpenAi,
    };
    let error = timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the failed session did not end")
        .expect_err("a foreign close failure reaches the caller");
    assert!(matches!(
        error,
        RealtimeSessionError::UnexpectedClose { .. }
    ));
    assert_eq!(
        error.to_string(),
        "Unexpected error while closing WebSocket: the socket is gone"
    );
}

#[tokio::test]
async fn a_generic_close_failure_keeps_its_own_class() {
    let fixture = refused_fixture(ClientCloseError::Other {
        message: String::from("the close is not a runtime failure"),
    })
    .await;
    let connection = RealtimeConnection {
        args: args(MODEL, Some("http://127.0.0.1:9"), Some(API_KEY)),
        branch: Branch::OpenAi,
    };
    let error = timeout(TEST_TIMEOUT, run(connection, &fixture))
        .await
        .expect("the failed session did not end")
        .expect_err("the generic close failure reaches the caller");
    assert!(matches!(error, RealtimeSessionError::Close(_)));
    assert_eq!(error.to_string(), "the close is not a runtime failure");
}

async fn refused_fixture(close_error: ClientCloseError) -> Fixture {
    let fixture = Fixture::new(
        Arc::new(FailingDialer {
            error: DialError::Os {
                message: String::from("the socket refused"),
            },
            attempts: AtomicUsize::new(0),
        }),
        String::new(),
        WebSocketScope::default(),
    );
    fixture.refuse_close(close_error).await;
    fixture
}

fn attempts(recorder: &RecordingDialer) -> usize {
    observations(recorder).len()
}

fn observations(recorder: &RecordingDialer) -> MutexGuard<'_, Vec<DialObservation>> {
    recorder
        .observations
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn socket_log(fixture: &Fixture) -> MutexGuard<'_, SocketLog> {
    fixture
        .socket_log
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn vertex_requests(configs: &TestConfigs) -> MutexGuard<'_, Vec<VertexObservation>> {
    configs
        .vertex_requests
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn seen_api_keys(config: &TestConfig) -> Vec<Option<String>> {
    config
        .seen_api_keys
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

async fn wait_changed(fixture: &Fixture) {
    timeout(TEST_TIMEOUT, fixture.changed.notified())
        .await
        .expect("the client did not receive a frame");
}

fn assert_openai_dial(observed: &DialObservation, server: &Server) {
    assert_eq!(
        observed.url,
        format!("{}/v1/realtime?model={MODEL}", server.ws_base())
    );
    assert_eq!(observed.open_timeout, Duration::from_secs(10));
    assert_eq!(observed.ssl, RealtimeSsl::Disabled);
    assert_eq!(observed.max_size, support::MAX_MESSAGE_SIZE);
    assert_eq!(
        header(&observed.headers, "Authorization"),
        format!("Bearer {API_KEY}")
    );
    assert_eq!(header(&observed.headers, "OpenAI-Beta"), "realtime=v1");
}

fn assert_azure_dial(observed: &DialObservation) {
    assert_eq!(
        observed.url,
        format!(
            "wss://example.openai.azure.com/openai/realtime?api-version=2024-10-01-preview&deployment={MODEL}"
        )
    );
    assert_eq!(header(&observed.headers, "api-key"), API_KEY);
    assert_eq!(observed.ssl, RealtimeSsl::Shared(Verification::Enabled));
    assert_eq!(observed.open_timeout, Duration::from_secs(10));
}

fn assert_azure_close(fixture: &Fixture) {
    let log = socket_log(fixture);
    assert_eq!(log.sent, vec![String::from(SESSION_CREATED)]);
    assert_eq!(
        log.closes,
        vec![(
            1000_u16,
            Some(String::from("upstream websocket closed with code 1000"))
        )]
    );
}

fn assert_openai_preview(fixture: &Fixture, server: &Server) {
    let book = fixture.book.lock().unwrap_or_else(PoisonError::into_inner);
    let first = book.pre_calls.first().cloned().expect("the preview record");
    drop(book);
    let (record, api_key) = first;
    assert_eq!(api_key, API_KEY);
    let base = format!("{}/v1/realtime?model={MODEL}", server.ws_base());
    assert_eq!(record.get("api_base"), Some(&Json::Text(base)));
    let headers = match record.get("headers") {
        Some(Json::Object(headers)) => headers,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => panic!("the preview headers are missing"),
    };
    assert_eq!(
        headers.get("Authorization"),
        Some(&Json::Text(String::from("REDACTED")))
    );
    assert_eq!(
        headers.get("OpenAI-Beta"),
        Some(&Json::Text(String::from("realtime=v1")))
    );
    let query = match record.get("complete_input_dict") {
        Some(Json::Object(complete)) => complete.get("query_params"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    let expected = IndexMap::from([(String::from("model"), Json::Text(String::from(MODEL)))]);
    assert_eq!(query, Some(&Json::Object(expected)));
}

fn exposed_secret(secret: Option<&SecretString>) -> Option<String> {
    secret.map(|value| value.expose_secret().to_owned())
}

fn bedrock_auth_params() -> RealtimeConnectParams {
    let tags = Json::List(vec![Json::Object(IndexMap::from([
        (String::from("Key"), Json::Text(String::from("team"))),
        (String::from("Value"), Json::Text(String::from("realtime"))),
    ]))]);
    RealtimeConnectParams {
        aws_access_key_id: Some(SecretString::from("AKIAEXAMPLE")),
        aws_secret_access_key: Some(SecretString::from("secret-key")),
        aws_session_token: Some(SecretString::from("session-token")),
        aws_session_name: Some(String::from("session")),
        aws_profile_name: Some(String::from("profile")),
        aws_role_name: Some(String::from("role")),
        aws_web_identity_token: Some(SecretString::from("web-identity")),
        aws_sts_endpoint: Some(String::from("https://sts.example")),
        aws_external_id: Some(String::from("external")),
        aws_session_tags: Some(tags),
        ..connect_params()
    }
}

fn expected_session_tags() -> SessionTagValue {
    SessionTagValue::List(vec![SessionTagValue::Mapping(IndexMap::from([
        (
            String::from("Key"),
            SessionTagValue::Text(String::from("team")),
        ),
        (
            String::from("Value"),
            SessionTagValue::Text(String::from("realtime")),
        ),
    ]))])
}

fn assert_bedrock_settings(settings: &AwsSettings) {
    assert_eq!(
        exposed_secret(settings.access_key_id.as_ref()),
        Some(String::from("AKIAEXAMPLE"))
    );
    assert_eq!(
        exposed_secret(settings.secret_access_key.as_ref()),
        Some(String::from("secret-key"))
    );
    assert_eq!(
        exposed_secret(settings.session_token.as_ref()),
        Some(String::from("session-token"))
    );
    assert_eq!(settings.session_name.as_deref(), Some("session"));
    assert_eq!(settings.profile_name.as_deref(), Some("profile"));
    assert_eq!(settings.role_name.as_deref(), Some("role"));
    assert_eq!(
        exposed_secret(settings.web_identity_token.as_ref()),
        Some(String::from("web-identity"))
    );
    assert_eq!(
        settings.sts_endpoint.as_deref(),
        Some("https://sts.example")
    );
    assert_eq!(settings.external_id.as_deref(), Some("external"));
    assert_eq!(settings.session_tags, Some(expected_session_tags()));
}
