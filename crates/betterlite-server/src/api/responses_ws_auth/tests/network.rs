#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use futures_util::{SinkExt as _, Stream, StreamExt as _};
use http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Error, Message, client::IntoClientRequest as _};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, accept_async, connect_async};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::app::inference::pre_call::pre_call_step;
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{router, state_for};
use crate::server::tests::serve_once;
use crate::state::ServerState;
use crate::virtual_key_auth::websocket::{
    SocketAnswer, SocketException, SocketRequest, authenticate,
};

use super::super::{
    ALIAS,
    live::{gateway, upgrade},
};
use super::{CREATE, FLAT};
use crate::app::inference::router_calls::router_calls;

pub(super) type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn source(base: &str) -> String {
    format!(
        "general_settings:\n  master_key: sk-fixed\nrouter_settings:\n  model_group_alias: {{gpt-alias: gpt-4o}}\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {base}/v1\n      api_key: sk-provider\n  - model_name: managed\n    litellm_params:\n      model: anthropic/claude-sonnet-4-5\n      api_key: sk-provider\n      api_base: {base}\n"
    )
}

fn configured(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

fn installed(state: Arc<ServerState>) -> Arc<ServerState> {
    // startup installs the router the transport selects through
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
    state
}

pub(crate) fn server(base: &str) -> Arc<ServerState> {
    installed(configured(&source(base)))
}

// a plain row under the fixture's groups, named for the test that reads it
fn plain(base: &str, name: &str) -> String {
    format!(
        "{}  - model_name: {name}\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {base}/v1\n      api_key: sk-provider\n",
        source(base)
    )
}

// the config loader takes no Responses params on a row, so they go on the live router's entry before it installs
fn extended(yaml: &str, model: &str, params: &str) -> Arc<ServerState> {
    let state = configured(yaml);
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let added: JsonObject = serde_json::from_str(params).unwrap();
    let entry = parts
        .entries
        .iter_mut()
        .find(|entry| entry.model_name == model);
    entry.unwrap().litellm_params.extend(added);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

// a row whose litellm_params carry request defaults for every response.create
fn tuned(base: &str) -> Arc<ServerState> {
    let params = r#"{"instructions":"speak","extra_body":{"service_tier":"flex"}}"#;
    extended(&plain(base, "tuned"), "tuned", params)
}

// the router's default instructions under a row that also names instructions and a previous_response_id
fn defaulted(base: &str) -> Arc<ServerState> {
    let settings = "router_settings:\n  default_litellm_params: {instructions: from-default}\n";
    let yaml = plain(base, "chained").replacen("router_settings:\n", settings, 1);
    let params = r#"{"instructions":"speak","previous_response_id":"resp_row"}"#;
    extended(&yaml, "chained", params)
}

// the proxy before its first router: the model read-through installs it on the first miss
pub(super) fn late(base: &str) -> Arc<ServerState> {
    let mut state = configured(&source(base));
    let reader = FirstRouter {
        handle: Arc::clone(&state.shared.router),
        config: Config::clone(&state.config),
    };
    Arc::get_mut(&mut state)
        .unwrap()
        .model_read_through
        .read_through = Some(Arc::new(reader));
    assert!(state.shared.router.get().is_none());
    state
}

// the gpt-4o group's only row is blocked, as a model_info the config loader does not keep would mark it
pub(super) fn paused(base: &str) -> Arc<ServerState> {
    let state = configured(&source(base));
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    parts.entries[0]
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

struct FirstRouter {
    handle: Arc<RouterHandle>,
    config: Config,
}

#[async_trait]
impl ModelReadThrough for FirstRouter {
    async fn attempt_model(&self, _model: &str) -> bool {
        self.handle
            .install_from_config(&self.config, false, RouterConstruction::default())
            .unwrap()
    }
}

pub(super) async fn denied(path: &str, auth: Option<&str>, expected: &str) {
    let state = server("http://127.0.0.1:1");
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let mut request = Request::get(path)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .body(Body::empty())
        .unwrap();
    if let Some(value) = auth {
        request
            .headers_mut()
            .insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
    }
    dependency_denial(&state, request.headers(), path, expected).await;
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );
}

pub(super) async fn connect(
    path: &str,
    app: Router,
    tasks: &mut JoinSet<()>,
    protocol: &str,
) -> Client {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}{path}", listener.local_addr().unwrap());
    tasks.spawn(async move {
        let (stream, remote) = listener.accept().await.unwrap();
        serve_once(app, stream, remote).await;
    });
    let mut request = url.into_client_request().unwrap();
    if protocol == "beta" {
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer sk-fixed"),
        );
    }
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_str(&format!("{protocol}, responses.v1")).unwrap(),
    );
    let (client, reply) = connect_async(request).await.unwrap();
    assert_eq!(reply.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(reply.headers().get(header::CONNECTION).unwrap(), "upgrade");
    assert_eq!(
        reply.headers().get(header::SEC_WEBSOCKET_PROTOCOL).unwrap(),
        protocol
    );
    client
}

// A refused upgrade is an ordinary response, so the client can opt out of keep-alive.
#[tokio::test]
async fn ordinary_response_closes() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(server("http://127.0.0.1:1"), Router::new(), Router::new());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (stream, remote) = listener.accept().await.unwrap();
        serve_once(app, stream, remote).await;
    });
    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(b"GET /v1/responses HTTP/1.1\r\nhost: localhost\r\nconnection: upgrade, close\r\nupgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n\r\n")
        .await
        .unwrap();
    let mut raw = String::new();
    timeout(Duration::from_secs(5), client.read_to_string(&mut raw))
        .await
        .unwrap()
        .unwrap();
    assert!(raw.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{raw}");
    assert!(raw.contains("\r\nconnection: close\r\n"), "{raw}");
    assert!(!raw.contains("upgrade"), "{raw}");
    assert!(raw.ends_with("\r\n\r\n"), "{raw}");
    timeout(Duration::from_secs(5), tasks.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

pub(super) async fn receive<Peer>(peer: &mut Peer) -> Message
where
    Peer: Stream<Item = Result<Message, Error>> + Unpin + Send,
{
    timeout(Duration::from_secs(5), peer.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn native_pair(
    path: &str,
    first: &str,
    tasks: &mut JoinSet<()>,
) -> (Client, WebSocketStream<TcpStream>) {
    native_pair_over(path, first, tasks, server).await
}

async fn native_pair_over(
    path: &str,
    first: &str,
    tasks: &mut JoinSet<()>,
    build: fn(&str) -> Arc<ServerState>,
) -> (Client, WebSocketStream<TcpStream>) {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", upstream.local_addr().unwrap());
    let app = router(build(&base), Router::new(), Router::new());
    let mut client = connect(path, app, tasks, "beta").await;
    client.send(Message::text(first)).await.unwrap();
    let (tcp, _address) = timeout(Duration::from_secs(10), upstream.accept())
        .await
        .unwrap()
        .unwrap();
    (client, accept_async(tcp).await.unwrap())
}

pub(super) async fn routed(path: &str) {
    let mut tasks = JoinSet::new();
    let (mut client, mut backend) = native_pair(path, FLAT, &mut tasks).await;
    assert_eq!(receive(&mut backend).await, Message::text(FLAT));
    let reply = Message::text(r#"{"type":"response.created"}"#);
    backend.send(reply.clone()).await.unwrap();
    assert_eq!(receive(&mut client).await, reply);
    client.close(None).await.unwrap();
    assert!(matches!(receive(&mut backend).await, Message::Close(_)));
    tasks.shutdown().await;
}

pub(super) async fn accepted(path: &str) {
    let mut tasks = JoinSet::new();
    let app = router(server("http://127.0.0.1:1"), Router::new(), Router::new());
    let mut client = connect(path, app, &mut tasks, "openai-insecure-api-key.sk-fixed").await;
    client.send(Message::text("{")).await.unwrap();
    assert_eq!(
        receive(&mut client).await,
        Message::text(
            r#"{"type": "error", "error": {"type": "invalid_request_error", "message": "First message is not valid JSON."}}"#
        )
    );
    let Message::Close(Some(close)) = receive(&mut client).await else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 1008);
    assert_eq!(close.reason.as_str(), "Invalid JSON in first message");
    tasks.shutdown().await;
}

#[tokio::test]
async fn managed_warmup() {
    let mut tasks = JoinSet::new();
    let mut state = server("http://127.0.0.1:1");
    let instance = Arc::get_mut(&mut state).unwrap();
    let executor = Arc::get_mut(&mut instance.executor).unwrap();
    executor.clock = || 1_706_745_600;
    executor.next_id = || Uuid::from_u128(0x1a);
    let app = router(state, Router::new(), Router::new());
    let mut client = connect("/responses?model=managed", app, &mut tasks, "beta").await;
    client
        .send(Message::text(
            r#"{"type":"response.create","generate":false}"#,
        ))
        .await
        .unwrap();
    warmup_event(&mut client, "response.created").await;
    warmup_event(&mut client, "response.completed").await;
    client
        .send(Message::text(
            r#"{"type":"response.create","generate":false}"#,
        ))
        .await
        .unwrap();
    warmup_event(&mut client, "response.created").await;
    warmup_event(&mut client, "response.completed").await;
    tasks.shutdown().await;
}

async fn warmup_event(client: &mut Client, kind: &str) {
    let reply = receive(client).await;
    let data: Object = serde_json::from_str(reply.to_text().unwrap()).unwrap();
    assert_eq!(data.get("type").unwrap(), kind);
    let response = data.get("response").unwrap();
    assert_eq!(response.get("model").unwrap(), "managed");
    assert_eq!(
        response.get("created_at").unwrap().as_i64(),
        Some(1_706_745_600)
    );
    assert_eq!(
        response.get("id").unwrap(),
        "resp_warmup_0000000000000000000000000000001a"
    );
}

// the old pick answered a model only the router knows as unknown
#[tokio::test]
async fn router_alias_reaches_its_row() {
    let mut tasks = JoinSet::new();
    let first = r#"{"type":"response.create"}"#;
    let (_client, mut backend) = native_pair("/responses?model=gpt-alias", first, &mut tasks).await;
    assert!(matches!(receive(&mut backend).await, Message::Text(_)));
    tasks.shutdown().await;
}

#[tokio::test]
async fn rewritten_first_text() {
    let mut tasks = JoinSet::new();
    let (mut client, mut backend) = native_pair(
        "/responses?model=gpt-4o",
        r#"{"type":"response.create"}"#,
        &mut tasks,
    )
    .await;
    let first = receive(&mut backend).await;
    assert_eq!(
        first,
        Message::text(r#"{"type": "response.create", "model": "gpt-4o"}"#)
    );
    client.send(Message::text(FLAT)).await.unwrap();
    let next = receive(&mut backend).await;
    assert_eq!(next, Message::text(FLAT));
    tasks.shutdown().await;
}

async fn dependency_denial(
    state: &Arc<ServerState>,
    headers: &HeaderMap,
    path: &str,
    expected: &str,
) {
    let socket = SocketRequest {
        headers,
        query: None,
        scope_path: Some(path),
        root_path: None,
        app_root_path: None,
        body: Vec::new(),
    };
    let denial = authenticate(
        Arc::clone(state),
        state.config.general_settings.master_key.clone(),
        socket,
    )
    .await;
    let SocketAnswer::Denied(refused) = denial else {
        panic!("expected a refusal")
    };
    assert_eq!(refused.close_code, Some(1008));
    let SocketException::Http { status, detail } = refused.exception else {
        panic!("expected an HTTP error")
    };
    assert_eq!(status, 403);
    assert_eq!(detail, expected);
}

#[tokio::test]
async fn upstream_rate_limit() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", upstream.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let refusal = Router::new().fallback(|| async { StatusCode::TOO_MANY_REQUESTS });
        axum::serve(upstream, refusal).await.unwrap();
    });
    let app = router(server(&base), Router::new(), Router::new());
    let mut client = connect("/responses?model=gpt-4o", app, &mut tasks, "beta").await;
    client.send(Message::text(FLAT)).await.unwrap();
    refused(client).await;
    tasks.shutdown().await;
}

pub(super) async fn refused(mut client: Client) {
    let error = timeout(Duration::from_secs(10), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        error,
        Message::text(
            r#"{"type":"error","error":{"type":"server_error","message":"Upstream realtime handshake rejected with HTTP 429"}}"#
        )
    );
    let end = receive(&mut client).await;
    let Message::Close(Some(close)) = end else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 1013);
    assert_eq!(
        close.reason.as_str(),
        "Upstream realtime handshake rejected with HTTP 429"
    );
}

// a TLS policy that can't be built fails the session with its own text before any upstream connect
#[tokio::test]
async fn tls_policy_failure() {
    let mut tasks = JoinSet::new();
    let original = server("http://127.0.0.1:1");
    let _calls = router_calls(&original).unwrap();
    let mut instance = ServerState::new(
        &original.config,
        Arc::clone(&original.executor),
        Arc::clone(&original.shared),
    );
    instance.config.litellm_settings.ssl_security_level = Some(String::from("2"));
    let state = Arc::new(instance);
    // The full router rejects this policy at startup, before the gateway can report it.
    let live = gateway(&state, pre_call_step(&state), Router::new());
    let route = Router::new().route(ALIAS, get(upgrade)).with_state(live);
    let app = with_key_auth(route, &state);
    let mut client = connect("/responses?model=gpt-4o", app, &mut tasks, "beta").await;
    client.send(Message::text(FLAT)).await.unwrap();
    let Message::Close(Some(close)) = receive(&mut client).await else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert_eq!(
        close.reason.as_str(),
        "Internal server error: SSL_SECURITY_LEVEL is not supported by rustls"
    );
    tasks.shutdown().await;
}

// the row's litellm_params are the generic call's kwargs, so its instructions fill the frame and its extra_body overrides it
#[tokio::test]
async fn row_defaults_reach_the_upstream_frame() {
    let mut tasks = JoinSet::new();
    let (_client, mut backend) =
        native_pair_over("/responses?model=tuned", CREATE, &mut tasks, tuned).await;
    let first = receive(&mut backend).await;
    let frame: Object = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(frame.get("type").unwrap(), "response.create");
    assert_eq!(frame.get("instructions").unwrap(), "speak");
    assert_eq!(frame.get("service_tier").unwrap(), "flex");
    assert!(!frame.contains_key("extra_body"));
    tasks.shutdown().await;
}

// route_request's model read-through installs the first router on the miss, and the retry dials its row
#[tokio::test]
async fn read_through_serves_the_first_miss() {
    let mut tasks = JoinSet::new();
    let (_client, mut backend) =
        native_pair_over("/responses?model=gpt-4o", FLAT, &mut tasks, late).await;
    assert_eq!(receive(&mut backend).await, Message::text(FLAT));
    tasks.shutdown().await;
}

// _update_kwargs_with_default_litellm_params fills the kwargs before the row's params go under them, the client's own keys win over both, and the routing hints never become defaults
#[tokio::test]
async fn router_defaults_fill_every_turn_without_routing_hints() {
    let mut tasks = JoinSet::new();
    let (mut client, mut backend) =
        native_pair_over("/responses?model=chained", CREATE, &mut tasks, defaulted).await;
    let first = receive(&mut backend).await;
    let opened: Object = serde_json::from_str(first.to_text().unwrap()).unwrap();
    assert_eq!(opened.get("instructions").unwrap(), "from-default");
    assert!(!opened.contains_key("previous_response_id"));
    let own = r#"{"type":"response.create","instructions":"mine"}"#;
    client.send(Message::text(own)).await.unwrap();
    let next = receive(&mut backend).await;
    let turn: Object = serde_json::from_str(next.to_text().unwrap()).unwrap();
    assert_eq!(turn.get("instructions").unwrap(), "mine");
    assert!(!turn.contains_key("previous_response_id"));
    tasks.shutdown().await;
}
