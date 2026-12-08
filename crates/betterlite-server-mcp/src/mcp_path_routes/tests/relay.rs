use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::body::to_bytes;
use axum::http::{StatusCode, header};
use bytes::Bytes;

use super::{DetailBody, FakeHandler, HandlerAnswer, request};
use crate::mcp::transport_handler::McpForwardScope;
use crate::mcp_path_routes::handler::relay_mcp_response;

#[tokio::test(start_paused = true)]
async fn relay_times_out_when_the_handler_never_answers() {
    let handler = FakeHandler::answering(HandlerAnswer::Pending);
    let response = relay_mcp_response(
        &handler,
        request("POST", "/mcp", "{}"),
        "/mcp",
        None,
        McpForwardScope::None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "application/json"
    );
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: DetailBody = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.detail, "MCP handler did not respond in time");
}

#[tokio::test]
async fn relay_streams_the_handler_body() {
    let handler = FakeHandler::answering(HandlerAnswer::Streaming {
        chunks: &["first", "second"],
    });
    let response = relay_mcp_response(
        &handler,
        request("POST", "/mcp", "{}"),
        "/mcp",
        None,
        McpForwardScope::None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "text/event-stream"
    );
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(b"firstsecond"));
}

#[tokio::test]
async fn relay_keeps_the_handler_status_and_body() {
    let handler = FakeHandler::answering(HandlerAnswer::Answer {
        status: 201,
        body: "made",
    });
    let response = relay_mcp_response(
        &handler,
        request("POST", "/mcp", "{}"),
        "/mcp",
        None,
        McpForwardScope::None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes, Bytes::from_static(b"made"));
}

#[tokio::test]
async fn relay_renders_a_handler_error() {
    let handler = FakeHandler::answering(HandlerAnswer::Failing);
    let response = relay_mcp_response(
        &handler,
        request("POST", "/mcp", "{}"),
        "/mcp",
        None,
        McpForwardScope::None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: DetailBody = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.detail, "handler refused");
}

#[tokio::test]
async fn dropping_the_response_stops_the_handler() {
    let signal = Arc::new(AtomicBool::new(false));
    let handler = FakeHandler::answering(HandlerAnswer::Guarded {
        signal: Arc::clone(&signal),
    });
    {
        let response = relay_mcp_response(
            &handler,
            request("POST", "/mcp", "{}"),
            "/mcp",
            None,
            McpForwardScope::None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!signal.load(Ordering::SeqCst));
    }
    assert!(signal.load(Ordering::SeqCst));
}
