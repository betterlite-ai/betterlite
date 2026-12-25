use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::body::{Body, to_bytes};
use axum::extract::OriginalUri;
use axum::extract::connect_info::ConnectInfo;
use axum::http::{Request, Uri, header};
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;

use super::super::failure::ToolCallFailure;
use super::super::{TOOLS_CALL_PATH, ToolCallState, mount};
use super::support::{
    ALPHA, FakeDeps, FakeLogs, RESTRICTED, ToolReply, server, state, text_result,
    upstream_auth_error, user_auth,
};

fn context() -> AuthContext {
    let mut context = master_caller();
    context.principal.source_key = SourceKey(Some(user_auth()));
    context
}

fn post(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(TOOLS_CALL_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("a request")
}

async fn send(
    state: ToolCallState<FakeDeps, FakeLogs>,
    request: Request<Body>,
) -> (u16, BTreeMap<String, String>, JsonValue) {
    let response = mount(state)
        .oneshot(request)
        .await
        .expect("the route answers");
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a response body");
    let body = serde_json::from_slice(&bytes).expect("a JSON body");
    (status, headers, body)
}

fn allow(ids: &[&str]) -> FakeDeps {
    FakeDeps {
        allowed: ids.iter().map(|id| (*id).to_owned()).collect(),
        // ast-grep-ignore: no-default-struct-update - the fixture sets only the allowed server ids
        ..FakeDeps::default()
    }
}

#[tokio::test]
async fn handler_requires_an_authenticated_principal() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let (status, _headers, _body) = send(state, post(r#"{"name":"echo","server_id":"s1"}"#)).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn handler_serves_a_tool_call() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let mut request = post(r#"{"name":"echo","server_id":"s1"}"#);
    request.extensions_mut().insert(context());
    let (status, _headers, body) = send(state, request).await;
    assert_eq!(status, 200);
    let result: CallToolResult = serde_json::from_value(body).expect("a tool result");
    assert_eq!(result, text_result("ok"));
}

#[tokio::test]
async fn handler_rejects_a_malformed_body() {
    let state = state(allow(&["s1"]), FakeLogs::default(), vec![server(ALPHA)]);
    let mut request = post("{");
    request.extensions_mut().insert(context());
    let (status, _headers, body) = send(state, request).await;
    assert_eq!(status, 400);
    assert_eq!(
        body.get("detail").and_then(JsonValue::as_str),
        Some("the request body is not valid JSON")
    );
}

#[tokio::test]
async fn handler_passes_the_original_path_to_the_relay() {
    let ports = FakeDeps {
        execute: ToolReply::Fail(ToolCallFailure::UpstreamAuth(upstream_auth_error(
            401, None, "alpha",
        ))),
        ..allow(&["s1"])
    };
    let state = state(ports, FakeLogs::default(), vec![server(ALPHA)]);
    let mut request = Request::builder()
        .method("POST")
        .uri(TOOLS_CALL_PATH)
        .header(header::HOST, "proxy:4000")
        .body(Body::from(r#"{"name":"echo","server_id":"s1"}"#))
        .expect("a request");
    request.extensions_mut().insert(context());
    request
        .extensions_mut()
        .insert(OriginalUri(Uri::from_static("/alpha/mcp")));
    let (status, headers, _body) = send(state, request).await;
    assert_eq!(status, 401);
    assert_eq!(
        headers.get("www-authenticate").map(String::as_str),
        Some(
            "Bearer resource_metadata=\"http://proxy:4000/.well-known/oauth-protected-resource/alpha/mcp\""
        )
    );
}

#[tokio::test]
async fn handler_passes_the_peer_address_to_the_ip_filter() {
    let state = state(
        allow(&["s3"]),
        FakeLogs::default(),
        vec![server(RESTRICTED)],
    );
    let mut request = post(r#"{"name":"echo","server_id":"s3"}"#);
    request.extensions_mut().insert(context());
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 9], 4000))));
    let (status, _headers, body) = send(state, request).await;
    assert_eq!(status, 403);
    let detail = body.get("detail").expect("a detail body");
    assert_eq!(
        detail.get("error").and_then(JsonValue::as_str),
        Some("ip_filtering")
    );
    assert!(
        detail
            .get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|message| message.contains("203.0.113.9"))
    );
}

#[tokio::test]
async fn handler_fails_closed_for_a_restricted_server_without_a_peer_address() {
    let state = state(
        allow(&["s3"]),
        FakeLogs::default(),
        vec![server(RESTRICTED)],
    );
    let mut request = post(r#"{"name":"echo","server_id":"s3"}"#);
    request.extensions_mut().insert(context());
    let (status, _headers, body) = send(state, request).await;
    assert_eq!(status, 403);
    let detail = body.get("detail").expect("a detail body");
    assert_eq!(
        detail.get("error").and_then(JsonValue::as_str),
        Some("ip_filtering")
    );
    assert!(
        detail
            .get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|message| message.contains("your IP address ()"))
    );
}
