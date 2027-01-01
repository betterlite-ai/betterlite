#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::routing::get;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_openai::openai_base_config::Object;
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
use super::FLAT;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) fn server(base: &str) -> Arc<ServerState> {
    let source = format!(
        "general_settings:\n  master_key: sk-fixed\nrouter_settings:\n  model_group_alias: {{gpt-alias: gpt-4o}}\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {base}/v1\n      api_key: sk-provider\n  - model_name: managed\n    litellm_params:\n      model: anthropic/claude-sonnet-4-5\n      api_key: sk-provider\n      api_base: {base}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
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

async fn connect(path: &str, app: Router, tasks: &mut JoinSet<()>, protocol: &str) -> Client {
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

async fn receive<Peer>(peer: &mut Peer) -> Message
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
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", upstream.local_addr().unwrap());
    let app = router(server(&base), Router::new(), Router::new());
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
    let error = timeout(Duration::from_secs(10), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        error,
        Message::text(
            r#"{"type": "error", "status": 429, "error": {"type": "rate_limit_exceeded", "message": "the websocket upgrade was answered with HTTP 429"}}"#
        )
    );
    let end = receive(&mut client).await;
    let Message::Close(Some(close)) = end else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert_eq!(close.reason.as_str(), "Internal server error");
    tasks.shutdown().await;
}

// a TLS policy that can't be built fails the session with its own text before any upstream connect
#[tokio::test]
async fn tls_policy_failure() {
    let mut tasks = JoinSet::new();
    let mut state = server("http://127.0.0.1:1");
    let instance = Arc::get_mut(&mut state).unwrap();
    instance.config.litellm_settings.ssl_security_level = Some(String::from("2"));
    // The full router rejects this policy at startup, before the gateway can report it.
    let live = gateway(&state, pre_call_step(&state), Router::new());
    let route = Router::new().route(ALIAS, get(upgrade)).with_state(live);
    let app = with_key_auth(route, &state);
    let mut client = connect("/responses?model=gpt-4o", app, &mut tasks, "beta").await;
    client.send(Message::text(FLAT)).await.unwrap();
    assert_eq!(
        receive(&mut client).await,
        Message::text(
            r#"{"type": "error", "status": 500, "error": {"type": "server_error", "message": "SSL_SECURITY_LEVEL is not supported by rustls"}}"#
        )
    );
    let Message::Close(Some(close)) = receive(&mut client).await else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert_eq!(close.reason.as_str(), "Internal server error");
    tasks.shutdown().await;
}
