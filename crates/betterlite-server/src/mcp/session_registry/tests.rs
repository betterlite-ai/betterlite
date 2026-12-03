#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use rmcp::ServerHandler;

use super::tracking::{Registration, RequestGuard, Tracking as _};
use super::{SessionRegistry, SystemClock};
use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::stream_transport::StreamTransport;

pub(super) fn registry() -> SessionRegistry {
    SessionRegistry {
        transport: Arc::new(StreamTransport::new(false)),
        clock: Arc::new(SystemClock),
        state: Mutex::default(),
    }
}

pub(super) fn registration(owner: &str) -> Registration {
    let fields = [
        ("user_id", "test-user"),
        ("user_email", "test@example.org"),
        ("key_alias", "test-key"),
        ("team_id", "test-team"),
        ("team_alias", "test-team-alias"),
    ]
    .map(|(name, value)| (name.to_owned(), JsonData::String(value.to_owned())));
    let auth = McpAuthFields {
        user_api_key_auth: Some(
            UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from(fields))).unwrap(),
        ),
        mcp_auth_header: None,
        mcp_servers: None,
        mcp_server_auth_headers: None,
        oauth2_headers: None,
        mcp_protocol_version: None,
        raw_headers: None,
        client_ip: Some("192.0.2.1".to_owned()),
    };
    Registration {
        auth: SessionAuth::new(auth),
        owner: owner.to_owned(),
        client_info: None,
    }
}

struct Handler;
impl ServerHandler for Handler {}

async fn initialize(registry: &SessionRegistry) -> String {
    let request = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(Body::from(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","#,
            r#""capabilities":{},"clientInfo":{"name":"test-client","version":"1"}}}"#
        )))
        .unwrap();
    let response = registry.transport.handle(request, Handler).await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = response
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let _body = to_bytes(response.into_body(), 8192).await.unwrap();
    id
}

pub(super) async fn live(registry: &SessionRegistry, owner: &str) -> String {
    let id = initialize(registry).await;
    let initialized = Request::builder()
        .method("POST")
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("mcp-session-id", &id)
        .body(Body::from(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        ))
        .unwrap();
    assert_eq!(
        registry
            .transport
            .handle(initialized, Handler)
            .await
            .status(),
        StatusCode::ACCEPTED
    );
    let mut guard = RequestGuard::default();
    registry.register(&id, registration(owner), &mut guard);
    registry.finish(guard, false);
    id
}
