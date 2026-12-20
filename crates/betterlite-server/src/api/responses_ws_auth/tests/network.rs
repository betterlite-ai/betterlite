#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use betterlite_config::loader::ConfigLoader;
use betterlite_openai::openai_base_config::Object;
use futures_util::{SinkExt as _, StreamExt as _};
use http::{HeaderValue, Request, StatusCode, header};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, accept_async, connect_async};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::routes::{router, tests::state_for};
use crate::state::ServerState;
use crate::virtual_key_auth::websocket::{
    SocketAnswer, SocketException, SocketRequest, authenticate,
};

use super::FLAT;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) fn server(base: &str) -> Arc<ServerState> {
    let source = format!(
        "general_settings:\n  master_key: sk-fixed\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {base}/v1\n      api_key: sk-provider\n  - model_name: managed\n    litellm_params:\n      model: anthropic/claude-sonnet-4-5\n      api_key: sk-provider\n      api_base: {base}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    state_for(&config)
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
    dependency_denial(&state, &request, expected).await;
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(
        to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn connect(
    path: &str,
    state: Arc<ServerState>,
    tasks: &mut JoinSet<()>,
    protocol: &str,
) -> Client {
    let app = router(state, Router::new(), Router::new());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}{path}", listener.local_addr().unwrap());
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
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
    assert_eq!(
        reply.headers().get(header::SEC_WEBSOCKET_PROTOCOL).unwrap(),
        protocol
    );
    client
}

pub(super) async fn routed(path: &str) {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", upstream.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    let mut client = connect(path, server(&base), &mut tasks, "beta").await;
    client.send(Message::text(FLAT)).await.unwrap();
    let (tcp, _address) = timeout(Duration::from_secs(10), upstream.accept())
        .await
        .unwrap()
        .unwrap();
    let mut backend = accept_async(tcp).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), backend.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::text(FLAT)
    );
    let reply = Message::text(r#"{"type":"response.created"}"#);
    backend.send(reply.clone()).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        reply
    );
    client.close(None).await.unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(5), backend.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::Close(_)
    ));
    tasks.shutdown().await;
}

pub(super) async fn accepted(path: &str) {
    let mut tasks = JoinSet::new();
    let mut client = connect(
        path,
        server("http://127.0.0.1:1"),
        &mut tasks,
        "openai-insecure-api-key.sk-fixed",
    )
    .await;
    client.send(Message::text("{")).await.unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        Message::text(
            r#"{"type": "error", "error": {"type": "invalid_request_error", "message": "First message is not valid JSON."}}"#
        )
    );
    let Message::Close(Some(close)) = timeout(Duration::from_secs(5), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
    else {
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
    let mut client = connect("/responses?model=managed", state, &mut tasks, "beta").await;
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
    let reply = timeout(Duration::from_secs(5), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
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

#[tokio::test]
async fn rewritten_first_text() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", upstream.local_addr().unwrap());
    let mut tasks = JoinSet::new();
    let mut client = connect("/responses?model=gpt-4o", server(&base), &mut tasks, "beta").await;
    client
        .send(Message::text(r#"{"type":"response.create"}"#))
        .await
        .unwrap();
    let (tcp, _address) = timeout(Duration::from_secs(10), upstream.accept())
        .await
        .unwrap()
        .unwrap();
    let mut backend = accept_async(tcp).await.unwrap();
    let first = timeout(Duration::from_secs(5), backend.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        first,
        Message::text(r#"{"type": "response.create", "model": "gpt-4o"}"#)
    );
    client.send(Message::text(FLAT)).await.unwrap();
    let next = timeout(Duration::from_secs(5), backend.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(next, Message::text(FLAT));
    tasks.shutdown().await;
}

async fn dependency_denial(state: &Arc<ServerState>, request: &Request<Body>, expected: &str) {
    let socket = SocketRequest {
        headers: request.headers(),
        query: None,
        scope_path: Some(request.uri().path()),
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
    let mut client = connect("/responses?model=gpt-4o", server(&base), &mut tasks, "beta").await;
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
    let end = timeout(Duration::from_secs(5), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Message::Close(Some(close)) = end else {
        panic!("expected close")
    };
    assert_eq!(u16::from(close.code), 1011);
    assert_eq!(close.reason.as_str(), "Internal server error");
    tasks.shutdown().await;
}
