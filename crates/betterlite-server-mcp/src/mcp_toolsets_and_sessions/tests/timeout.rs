#![cfg(test)]

use std::io;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use futures_util::stream::pending;

use super::support::{
    CreateBehavior, Reply, SessionFixture, ToolsetFixture, admin, call, delete, post,
};

const TOOLSET_URI: &str = "/v1/mcp/toolset";
const SESSIONS_URI: &str = "/v1/mcp/sessions";
const CREATE_BODY: &str = r#"{"toolset_name":"test-tools"}"#;

fn assert_request_timeout(reply: &Reply) {
    assert_eq!(reply.status(), StatusCode::REQUEST_TIMEOUT);
    let error = reply.error();
    assert_eq!(error.message, "request timed out");
    assert_eq!(error.kind, "invalid_request_error");
    assert_eq!(error.code.as_deref(), Some("408"));
}

#[tokio::test(start_paused = true)]
async fn a_stalled_request_body_times_out() {
    let fixture = ToolsetFixture::new();
    let mut request = Request::builder()
        .method("POST")
        .uri(TOOLSET_URI)
        .header("content-type", "application/json")
        .body(Body::from_stream(pending::<Result<Bytes, io::Error>>()))
        .unwrap();
    request.extensions_mut().insert(admin());
    let reply = call(fixture.router(), request).await;
    assert_request_timeout(&reply);
    assert!(fixture.store().created().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_pending_store_call_times_out() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::Pending);
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_request_timeout(&reply);
}

#[tokio::test(start_paused = true)]
async fn a_pending_session_terminate_times_out() {
    let fixture = SessionFixture::new();
    fixture.pending_terminate();
    let reply = call(
        fixture.router(),
        delete(&format!("{SESSIONS_URI}?user_id=test-user"), Some(&admin())),
    )
    .await;
    assert_request_timeout(&reply);
    assert_eq!(fixture.calls().len(), 1);
}
