#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, BodyDataStream};
use axum::http::{HeaderValue, Request, Response, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use futures_util::StreamExt as _;
use tokio::time::timeout;

use crate::mcp::transport_handler::test_support as support;
use crate::mcp::transport_handler::test_support::{AdmitMode, DEFAULT_API_KEY, INITIALIZE_BODY};

async fn stream_of(response: Response<Body>) -> (BodyDataStream, String) {
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let event = next_event(&mut stream).await;
    (stream, support::data_payload(&event))
}

async fn open_stream(router: &Router, request: Request<Body>) -> (BodyDataStream, String) {
    stream_of(support::send(router, request).await).await
}

async fn next_event(stream: &mut BodyDataStream) -> String {
    let chunk = timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("an event in time")
        .expect("an event")
        .expect("a chunk");
    String::from_utf8(chunk.to_vec()).expect("a utf-8 event")
}

async fn refused(mode: AdmitMode) -> Response<Body> {
    let mut ports = support::TestPorts::new();
    ports.admit_mode = mode;
    let transport = support::transport(ports);
    let router = support::router(&transport);
    support::send(&router, support::get("/mcp/sse", DEFAULT_API_KEY)).await
}

#[derive(serde::Deserialize)]
struct InitializeReply {
    result: InitializeResult,
}

#[derive(serde::Deserialize)]
struct InitializeResult {
    #[serde(rename = "serverInfo")]
    server_info: ServerInfo,
    instructions: Option<String>,
}

#[derive(serde::Deserialize)]
struct ServerInfo {
    name: String,
}

#[tokio::test]
async fn the_gates_refuse_before_admission() {
    let mut ports = support::TestPorts::new();
    ports.cors = vec!["https://allowed.test".to_owned()];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut bad_origin = support::get("/mcp/sse", DEFAULT_API_KEY);
    bad_origin
        .headers_mut()
        .insert("origin", HeaderValue::from_static("https://evil.test"));
    let origin_refusal = support::send(&router, bad_origin).await;
    assert_eq!(origin_refusal.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        support::body_text(origin_refusal).await,
        r#"{"detail":"Invalid Origin header"}"#
    );
    let mut bad_version = support::get("/mcp/sse", DEFAULT_API_KEY);
    bad_version.headers_mut().insert(
        "mcp-protocol-version",
        HeaderValue::from_static("1999-01-01"),
    );
    let version_response = support::send(&router, bad_version).await;
    assert_eq!(version_response.status(), StatusCode::BAD_REQUEST);
    let body: JsonValue = serde_json::from_str(&support::body_text(version_response).await)
        .expect("the version refusal");
    assert_eq!(body["error"]["code"], JsonValue::from(-32600));
    assert!(
        body["error"]["message"].as_str().is_some_and(
            |message| message.starts_with("Unsupported MCP-Protocol-Version 1999-01-01")
        ),
        "{body}"
    );
    assert!(
        support::events(&events).is_empty(),
        "no gate reached admission"
    );
}

#[tokio::test]
async fn admission_failures_render_the_mapped_errors() {
    let http = refused(AdmitMode::Http).await;
    assert_eq!(http.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        support::header(&http, "www-authenticate").as_deref(),
        Some("Bearer test")
    );
    assert_eq!(
        support::body_text(http).await,
        r#"{"detail":"Unauthorized"}"#
    );
    let upstream = refused(AdmitMode::Upstream).await;
    assert_eq!(upstream.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        support::header(&upstream, "www-authenticate").as_deref(),
        Some(
            r#"Bearer resource_metadata="https://proxy.test/.well-known/oauth-protected-resource/mcp/test-server""#
        )
    );
    let proxy = refused(AdmitMode::Proxy).await;
    assert_eq!(proxy.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(support::header(&proxy, "retry-after").as_deref(), Some("7"));
    assert_eq!(
        support::body_text(proxy).await,
        r#"{"detail":"rate limited"}"#
    );
    let other = refused(AdmitMode::Other).await;
    assert_eq!(other.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        support::body_text(other).await,
        r#"{"error":"MCP request failed","details":"test admission failure"}"#
    );
}

#[tokio::test]
async fn a_disallowed_client_is_refused_before_the_challenges() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    ports.allowlist = Some(support::allowlist(
        &[("good-client", "good")],
        "x-mcp-client-id",
    ));
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let mut request = support::get("/mcp/team-one", DEFAULT_API_KEY);
    request
        .headers_mut()
        .insert("x-mcp-client-id", HeaderValue::from_static("bad-client"));
    let error = transport
        .handle_sse(request)
        .await
        .expect_err("the client is refused");
    assert_eq!(error.status, 403);
    let details = error.detail["details"]
        .as_str()
        .expect("the refusal detail");
    assert!(details.contains("'bad-client'"), "{details}");
    assert!(details.contains("mcp_allowed_clients"), "{details}");
    assert_eq!(support::events(&events), vec!["admit".to_owned()]);
}

#[tokio::test]
async fn a_get_streams_initialize_results_for_the_scoped_server() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    ports.allowed = vec![support::server("team-one")];
    ports.instructions = Some("test instructions".to_owned());
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let request = support::get("/mcp/team-one", DEFAULT_API_KEY);
    let response = transport
        .handle_sse(request)
        .await
        .expect("the stream opens");
    let (mut stream, uri) = stream_of(response).await;
    let accepted = support::send(&router, support::post(&uri, INITIALIZE_BODY)).await;
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let reply: InitializeReply =
        serde_json::from_str(&support::data_payload(&next_event(&mut stream).await))
            .expect("the initialize reply");
    assert_eq!(reply.result.server_info.name, "team-one");
    assert_eq!(
        reply.result.instructions.as_deref(),
        Some("test instructions")
    );
    let recorded = support::events(&events);
    assert!(
        support::position(&recorded, "admit")
            < support::position(&recorded, "server_by_name:team-one")
    );
    assert!(
        support::position(&recorded, "server_by_name:team-one")
            < support::position(&recorded, "allowed_servers:team-one")
    );
    assert!(
        support::position(&recorded, "allowed_servers:team-one")
            < support::position(&recorded, "merge_instructions")
    );
}

#[tokio::test]
async fn the_message_endpoint_is_bound_to_the_streams_caller() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let (_stream, uri) = open_stream(&router, support::get("/mcp/sse", DEFAULT_API_KEY)).await;
    let refused = support::send(
        &router,
        support::post_with(&uri, INITIALIZE_BODY, None, "sk-other"),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    assert_eq!(support::body_text(refused).await, "Could not find session");
    let accepted = support::send(
        &router,
        support::post_with(&uri, INITIALIZE_BODY, None, DEFAULT_API_KEY),
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    assert_eq!(support::body_text(accepted).await, "Accepted");
}
