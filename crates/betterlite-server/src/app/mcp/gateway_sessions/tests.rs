#![cfg(test)]

use std::net::SocketAddr;
use std::process;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::request::Builder;
use axum::http::{Method, Request, StatusCode, header};
use betterlite_server_mcp::mcp::stream_transport::wire::MCP_SESSION_ID_HEADER;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::app::mcp::{mount, mount_public};
use crate::app::tests::master_key_config;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;

const PATH: &str = "/v1/mcp/sessions";
const MASTER: &str = "Bearer sk-master";
const LIMIT: usize = 0x0001_0000;
const INITIALIZE: &str = r#"{
    "jsonrpc": "2.0", "id": 1, "method": "initialize",
    "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "test-client", "version": "1"}
    }
}"#;

#[derive(Deserialize)]
struct Session {
    session_id_prefix: String,
}

#[derive(Deserialize)]
struct Group {
    label: Option<String>,
    count: usize,
}

#[derive(Deserialize)]
struct Report {
    worker_pid: u32,
    total_sessions: usize,
    by_client: Vec<Group>,
    by_user: Vec<Group>,
    sessions: Vec<Session>,
}

#[derive(Deserialize)]
struct Termination {
    worker_pid: u32,
    terminated_sessions: usize,
    sessions: Vec<Session>,
}

async fn authenticated(app: &Router, method: Method, path: &str, expected: StatusCode) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, MASTER)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    to_bytes(response.into_body(), LIMIT).await.unwrap()
}

#[rstest]
#[case::report(Method::GET, PATH, StatusCode::OK)]
#[case::no_selectors(Method::DELETE, PATH, StatusCode::BAD_REQUEST)]
#[case::short_prefix(
    Method::DELETE,
    "/v1/mcp/sessions?session_id_prefix=1234567",
    StatusCode::UNPROCESSABLE_ENTITY
)]
#[case::user(Method::DELETE, "/v1/mcp/sessions?user_id=u", StatusCode::OK)]
#[tokio::test]
async fn both_routes_require_a_key(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: StatusCode,
) {
    let state = state_for(&master_key_config());
    let keyed = with_key_auth(mount(Router::new(), &state), &state);
    let app = mount_public(keyed, &state);
    let request = Request::builder()
        .method(method.clone())
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = authenticated(&app, method, path, expected).await;
    assert!(!body.is_empty());
}

fn mcp_post() -> Builder {
    Request::post("/mcp")
        .extension(ConnectInfo("127.0.0.1:8080".parse::<SocketAddr>().unwrap()))
        .header(header::HOST, "gateway.example")
        .header(header::AUTHORIZATION, MASTER)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
}

async fn initialize(app: &Router) -> String {
    let request = mcp_post().body(Body::from(INITIALIZE)).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()[MCP_SESSION_ID_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), LIMIT).await.unwrap();
    assert!(!body.is_empty());
    id
}

async fn report(app: &Router) -> Report {
    let body = authenticated(app, Method::GET, PATH, StatusCode::OK).await;
    let result: Report = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.worker_pid, process::id());
    assert_eq!(result.total_sessions, result.sessions.len());
    result
}

fn assert_empty(result: &Report) {
    assert_eq!(result.total_sessions, 0);
    assert!(result.by_client.is_empty());
    assert!(result.by_user.is_empty());
    assert!(result.sessions.is_empty());
}

async fn mounted_with_server() -> Router {
    let state = state_for(&master_key_config());
    let servers = serde_json::from_str(
        r#"{
            "test_srv": {
                "server_id": "test_srv", "transport": "http", "url": "http://127.0.0.1:1/mcp",
                "available_on_public_internet": true, "allow_all_keys": true
            }
        }"#,
    )
    .unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let keyed = with_key_auth(mount(Router::new(), &state), &state);
    mount_public(keyed, &state)
}

#[tokio::test]
async fn reports_and_closes_the_session_opened_on_mcp() {
    let app = mounted_with_server().await;
    assert_empty(&report(&app).await);
    let id = initialize(&app).await;
    let prefix = id.get(..8).unwrap();
    let live = report(&app).await;
    assert_eq!(live.total_sessions, 1);
    assert_eq!(live.sessions[0].session_id_prefix, prefix);
    assert_eq!(live.by_client.len(), 1);
    assert_eq!(live.by_client[0].label.as_deref(), Some("test-client"));
    assert_eq!(live.by_client[0].count, 1);
    assert_eq!(live.by_user.len(), 1);
    assert_eq!(live.by_user[0].count, 1);

    let path = format!("{PATH}?session_id_prefix={prefix}");
    let body = authenticated(&app, Method::DELETE, &path, StatusCode::OK).await;
    let closed: Termination = serde_json::from_slice(&body).unwrap();
    assert_eq!(closed.worker_pid, process::id());
    assert_eq!(closed.terminated_sessions, 1);
    assert_eq!(closed.sessions.len(), 1);
    assert_eq!(closed.sessions[0].session_id_prefix, prefix);
    assert_empty(&report(&app).await);

    let replay = mcp_post()
        .header(MCP_SESSION_ID_HEADER, id)
        .body(Body::from(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#))
        .unwrap();
    let refused = app.oneshot(replay).await.unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
}
