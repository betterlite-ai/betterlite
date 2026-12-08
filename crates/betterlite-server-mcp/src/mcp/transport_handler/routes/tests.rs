#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use rstest::rstest;
use tokio::task::yield_now;
use tokio::time::advance;

use crate::mcp::session_registry::IDLE_TIMEOUT;
use crate::mcp::session_registry::tracking::Registration;
use crate::mcp::session_registry::tracking::RequestGuard;
use crate::mcp::session_registry::tracking::Tracking as _;
use crate::mcp::transport_handler::tests::support;
use crate::mcp::transport_handler::tests::support::{DEFAULT_API_KEY, INITIALIZE_BODY};

// with time paused the aborted cleanup can only be observed once every task has run
async fn settle() {
    for _turn in 0_i32..32_i32 {
        yield_now().await;
    }
}

#[tokio::test]
async fn enabled_answers_true() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let response = support::send(&router, support::get("/mcp/enabled", DEFAULT_API_KEY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        support::header(&response, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(support::body_text(response).await, r#"{"enabled":true}"#);
}

#[rstest]
#[case::sse_path("/mcp/sse")]
#[case::sse_slash_path("/mcp/sse/")]
#[tokio::test]
async fn the_legacy_sse_paths_reach_the_sse_handler(#[case] path: &str) {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let response = support::send(&router, support::get(path, DEFAULT_API_KEY)).await;
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    assert_eq!(
        support::header(&response, "content-type").as_deref(),
        Some("text/event-stream; charset=utf-8"),
        "{path}"
    );
}

#[rstest]
#[case::messages_path("/mcp/sse/messages")]
#[case::messages_slash_path("/mcp/sse/messages/")]
#[tokio::test]
async fn the_sse_message_paths_reach_the_sse_handler(#[case] path: &str) {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let response = support::send(&router, support::post(path, INITIALIZE_BODY)).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
    assert_eq!(
        support::body_text(response).await,
        "session_id is required",
        "{path}"
    );
}

#[tokio::test]
async fn every_other_mcp_path_reaches_the_streamable_handler() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let root = support::send(&router, support::post("/mcp/", INITIALIZE_BODY)).await;
    assert_eq!(root.status(), StatusCode::OK);
    assert!(support::header(&root, "mcp-session-id").is_some());
    let _root_body = support::body_text(root).await;
    let scoped = support::send(&router, support::post("/mcp/team-one", INITIALIZE_BODY)).await;
    assert_eq!(scoped.status(), StatusCode::OK);
    let _scoped_body = support::body_text(scoped).await;
    let recorded = support::events(&events);
    assert!(
        support::position(&recorded, "server_by_name:team-one")
            > support::position(&recorded, "admit")
    );
    let stale = "0123456789abcdef0123456789abcdef";
    let deletion = support::send(
        &router,
        support::delete("/mcp/anything", stale, DEFAULT_API_KEY),
    )
    .await;
    assert_eq!(deletion.status(), StatusCode::OK);
    assert_eq!(
        support::body_text(deletion).await,
        r#"{"message":"Session terminated successfully"}"#
    );
}

#[tokio::test(start_paused = true)]
async fn start_runs_the_cleanup_loop() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let first = support::initialize(&router, DEFAULT_API_KEY).await;
    let registry = transport.registry();
    assert_eq!(
        registry.owner_of(&first),
        Some(support::owner(DEFAULT_API_KEY))
    );
    transport.start();
    transport.start();
    // let the cleanup task register its timer at the current instant before the clock moves
    settle().await;
    assert!(transport.stateful.terminate(&first));
    advance(IDLE_TIMEOUT).await;
    settle().await;
    assert_eq!(
        registry.owner_of(&first),
        None,
        "the cleanup loop purges a closed session"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_ends_the_cleanup_and_closes_the_sessions() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let registry = transport.registry();
    transport.start();
    let second = support::initialize(&router, DEFAULT_API_KEY).await;
    assert!(transport.stateful.has_session(&second));
    transport.stop();
    settle().await;
    assert_eq!(
        registry.owner_of(&second),
        None,
        "stop closes every live session"
    );
    assert!(!transport.stateful.has_session(&second));
    let orphan = "ffffffffffffffffffffffffffffffff";
    let mut guard = RequestGuard::default();
    let registration = Registration {
        auth: support::session_auth(DEFAULT_API_KEY),
        owner: "orphan-owner".to_owned(),
        client_info: None,
    };
    registry.register(orphan, registration, &mut guard);
    registry.finish(guard, false);
    advance(IDLE_TIMEOUT).await;
    settle().await;
    assert_eq!(
        registry.owner_of(orphan),
        Some("orphan-owner".to_owned()),
        "stop aborts the cleanup loop"
    );
}
