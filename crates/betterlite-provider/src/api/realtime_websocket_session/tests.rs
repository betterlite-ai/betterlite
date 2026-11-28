#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::Duration;

use betterlite_context::resource_config_selection::realtime::RealtimeConfigTag;
use betterlite_core::api::realtime_backend_transport::dial::RealtimeSsl;
use betterlite_core::api::realtime_backend_transport::error::DialError;
use betterlite_core::api::realtime_connect::{
    AzureAdTokenRequest, Branch, RealtimeConnectDispatch, RealtimeConnectParams, RealtimeConnection,
};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::timeout;

use crate::api::realtime_websocket_session::{ProviderRealtimeDispatch, RealtimeSessionError};

use self::support::{
    Behaviour, DialObservation, FailingDialer, Fixture, RecordingDialer, SESSION_CREATED, Server,
    SocketLog, TEST_TIMEOUT, TestConfig, TestConfigs, TestRefresh, TestSources, TestTokens,
    VertexObservation, args, header, run, run_until, wait_for_attempts,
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
    assert!(observed.headers.get("OpenAI-Beta").is_none());
    drop(seen);
    let log = socket_log(&fixture);
    assert_eq!(log.sent, vec![String::from(XAI_REPAIRED)]);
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
    let fixture = Fixture::new(
        Arc::clone(&recorder),
        config_url.clone(),
        WebSocketScope::default(),
    );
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
    let request = requests.first().expect("the port request");
    assert_eq!(request.model, "gemini-live-2.5-flash");
    assert_eq!(request.access_token, "vertex-token");
    assert_eq!(request.project, "project-1");
    assert_eq!(request.location.as_deref(), Some("us-central1"));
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
        ..RealtimeConnectParams::default()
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
    let dispatch = ProviderRealtimeDispatch::new(
        Arc::clone(&configs),
        Arc::new(TestTokens),
        TestSources,
        BTreeMap::new(),
        false,
    );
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

fn assert_openai_preview(fixture: &Fixture, server: &Server) {
    let book = fixture.book.lock().unwrap_or_else(PoisonError::into_inner);
    let (record, api_key) = book.pre_calls.first().expect("the preview record");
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
