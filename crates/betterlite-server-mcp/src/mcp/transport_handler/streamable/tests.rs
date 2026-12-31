#![cfg(test)]

use std::collections::BTreeSet;
use std::io::Error;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use futures_util::stream;
use secrecy::ExposeSecret;
use tokio::time::{sleep, timeout};

use super::{Prepared, RequestInfo};
use crate::mcp::session_registry::MAX_SESSIONS_PER_OWNER;
use crate::mcp::session_registry::SessionRegistry;
use crate::mcp::session_registry::report::Reporting as _;
use crate::mcp::session_registry::tracking::RequestGuard;
use crate::mcp::session_registry::tracking::Tracking as _;
use crate::mcp::transport_checks::peek::PEEK_LIMIT;
use crate::mcp::transport_handler::McpForwardScope;
use crate::mcp::transport_handler::shared::RequestFacts;
use crate::mcp::transport_handler::tests::support;
use crate::mcp::transport_handler::tests::support::{
    DEFAULT_API_KEY, INITIALIZE_BODY, JSONRPC_RESPONSE_BODY, MODERN_TOOLS_LIST_BODY, TEST_IP,
    TOOLS_CALL_BODY, TOOLS_LIST_BODY,
};

fn info(rewritten_path: &str) -> RequestInfo {
    RequestInfo {
        rewritten_path: rewritten_path.to_owned(),
        original_path: None,
        proxy_mode: false,
        toolset_id: None,
        client_ip: Some(TEST_IP.to_owned()),
        facts: RequestFacts {
            base_url: support::BASE_URL.to_owned(),
            route_path: rewritten_path.to_owned(),
            root_path: String::new(),
            effective_root_path: String::new(),
        },
        configured: SpecVersion::ALL.to_vec(),
    }
}

#[tokio::test]
async fn the_origin_is_refused_before_admission() {
    let mut ports = support::TestPorts::new();
    ports.cors = vec!["https://allowed.test".to_owned()];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("origin", HeaderValue::from_static("https://evil.test"));
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        support::body_text(response).await,
        r#"{"detail":"Invalid Origin header"}"#
    );
    assert!(support::events(&events).is_empty());
}

#[tokio::test]
async fn an_unsupported_version_is_refused_before_admission() {
    let mut ports = support::TestPorts::new();
    ports.versions = vec![SpecVersion::Jun2025];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request.headers_mut().insert(
        "mcp-protocol-version",
        HeaderValue::from_static("1999-01-01"),
    );
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let _body = support::body_text(response).await;
    assert!(support::events(&events).is_empty());
}

#[tokio::test]
async fn a_disallowed_client_stops_before_the_challenges() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    ports.allowlist = Some(support::allowlist(
        &[("good-client", "good")],
        "x-mcp-client-id",
    ));
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-mcp-client-id", HeaderValue::from_static("bad-client"));
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("team-one"));
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = support::body_text(response).await;
    assert!(body.contains("'bad-client'"), "{body}");
    assert_eq!(support::events(&events), vec!["admit".to_owned()]);
}

#[tokio::test]
async fn the_path_servers_replace_the_admitted_servers() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![
        support::server("team-one"),
        support::server("header-server"),
    ];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/team-one", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("header-server"));
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _body = support::body_text(response).await;
    let recorded = support::events(&events);
    assert!(
        recorded
            .iter()
            .any(|event| event == "server_by_name:team-one"),
        "{recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|event| event == "server_by_name:header-server"),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn the_scoped_endpoint_names_the_server_and_carries_its_instructions() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    ports.allowed = vec![support::server("team-one")];
    ports.instructions = Some("team-one instructions".to_owned());
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let response = support::send(&router, support::post("/mcp/team-one", INITIALIZE_BODY)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = support::body_text(response).await;
    assert!(
        support::events(&events)
            .iter()
            .any(|event| event == "preflight:team-one:/mcp/team-one")
    );
    assert!(body.contains(r#""name":"team-one""#), "{body}");
    assert!(
        body.contains(r#""instructions":"team-one instructions""#),
        "{body}"
    );
}

#[tokio::test]
async fn missing_subject_token_challenges_the_scoped_server() {
    let mut server = support::server("team-one");
    server.fields.auth_type = Some(MCPAuth::Oauth2TokenExchange);
    server.fields.alias = Some("inventory".to_owned());
    let mut ports = support::TestPorts::new();
    ports.servers.push(server);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let request = support::post("/mcp/team-one", INITIALIZE_BODY);
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let challenge = support::header(&response, "www-authenticate").unwrap();
    assert!(challenge.starts_with(
        r#"Bearer resource_metadata="/.well-known/oauth-protected-resource/mcp/inventory", error="invalid_token","#,
    ));
    assert!(support::header(&response, "mcp-session-id").is_none());
}

#[tokio::test]
async fn the_toolset_scopes_the_auth_before_the_challenges() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    ports.toolset_ids = BTreeSet::from(["team-one".to_owned()]);
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("team-one"));
    let response = Box::pin(transport.handle(
        request,
        "/mcp/",
        None,
        McpForwardScope::Toolset("toolset-a".to_owned()),
    ))
    .await
    .expect("the request is handled");
    assert_eq!(response.status(), StatusCode::OK);
    let _body = support::body_text(response).await;
    let recorded = support::events(&events);
    assert!(
        support::position(&recorded, "apply_toolset_scope:toolset-a")
            < support::position(&recorded, "toolset_server_ids:toolset-a")
    );
    assert!(
        support::position(&recorded, "toolset_server_ids:toolset-a")
            < support::position(&recorded, "server_by_name:team-one")
    );
}

#[tokio::test]
async fn the_toolset_server_ids_filter_the_challenge() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    ports.toolset_ids = BTreeSet::from(["other".to_owned()]);
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("team-one"));
    let response = Box::pin(transport.handle(
        request,
        "/mcp/",
        None,
        McpForwardScope::Toolset("toolset-a".to_owned()),
    ))
    .await
    .expect("the request is handled");
    assert_eq!(response.status(), StatusCode::OK);
    let _body = support::body_text(response).await;
    let recorded = support::events(&events);
    assert!(
        recorded
            .iter()
            .any(|event| event == "server_by_name:team-one"),
        "{recorded:?}"
    );
    assert!(
        !recorded.iter().any(|event| event == "ensure_discovered"),
        "{recorded:?}"
    );
}

#[tokio::test]
async fn a_forbidden_toolset_is_refused() {
    let mut ports = support::TestPorts::new();
    ports.toolset_forbidden = true;
    let transport = support::transport(ports);
    let request = support::post("/mcp/", INITIALIZE_BODY);
    let error = Box::pin(transport.handle(
        request,
        "/mcp/",
        None,
        McpForwardScope::Toolset("forged".to_owned()),
    ))
    .await
    .expect_err("a forbidden toolset refuses the request");
    assert_eq!(error.status, 403);
    assert_eq!(
        error.detail,
        JsonValue::String("the toolset is not permitted".to_owned())
    );
}

#[tokio::test]
async fn the_client_cannot_scope_the_request_with_a_toolset_header() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-mcp-toolset-id", HeaderValue::from_static("forged"));
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("team-one"));
    let (request_parts, body) = request.into_parts();
    let prepared = Box::pin(super::prepare(
        &transport,
        request_parts,
        body,
        support::admitted(DEFAULT_API_KEY),
        info("/mcp/"),
    ))
    .await
    .expect("the request is prepared");
    let Prepared::Flow(flow, _replayed) = prepared else {
        panic!("the request reaches the transport");
    };
    assert!(flow.parts.headers.get("x-mcp-toolset-id").is_none());
    assert!(flow.scoped.toolset_allowed.is_none());
    assert!(
        !support::events(&events)
            .iter()
            .any(|event| event.starts_with("apply_toolset_scope"))
    );
}

#[tokio::test]
async fn the_owner_check_runs_before_the_body_is_read() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, "sk-owner").await;
    let (request_parts, _body) =
        support::post_with("/mcp/", TOOLS_LIST_BODY, Some(&id), "sk-other").into_parts();
    // a body that never yields proves the 403 comes before the peek reads anything
    let unreadable = stream::pending::<Result<Vec<u8>, Error>>();
    let refused = timeout(
        Duration::from_secs(1),
        support::send(
            &router,
            Request::from_parts(request_parts, Body::from_stream(unreadable)),
        ),
    )
    .await
    .expect("the owner check answers without reading the body");
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        support::body_text(refused).await,
        r#"{"error":"Forbidden","details":"mcp-session-id is bound to a different caller."}"#
    );
}

#[tokio::test]
async fn a_large_response_body_is_replayed_to_the_transport() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, DEFAULT_API_KEY).await;
    let padding = "x".repeat(PEEK_LIMIT);
    let body = format!(r#"{{"jsonrpc":"2.0","id":9,"result":{{"tools":[],"pad":"{padding}"}}}}"#);
    let response = support::send(
        &router,
        support::post_with("/mcp/", &body, Some(&id), DEFAULT_API_KEY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let _response_body = support::body_text(response).await;
}

#[tokio::test]
async fn the_passthrough_probe_runs_after_the_preemptive_challenge() {
    let mut ports = support::TestPorts::new();
    ports.allowed = vec![support::passthrough_server("team-one")];
    let events = Arc::clone(&ports.events);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-litellm-api-key", HeaderValue::from_static("sk-user"));
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_static("Bearer upstream-token"),
    );
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let _body = support::body_text(response).await;
    let recorded = support::events(&events);
    assert!(support::position(&recorded, "probe") > support::position(&recorded, "admit"));
    assert!(
        support::position(&recorded, "probe")
            < support::position(&recorded, "refuse_empty_initialize")
    );
}

#[tokio::test]
async fn the_debug_headers_reach_the_response() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-litellm-mcp-debug", HeaderValue::from_static("true"));
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("team-one"));
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        support::header(&response, "x-mcp-debug-outbound-url").as_deref(),
        Some("https://team-one.test/mcp")
    );
    assert_eq!(
        support::header(&response, "x-mcp-debug-server-auth-type").as_deref(),
        Some("(none)")
    );
    assert!(support::header(&response, "x-mcp-debug-inbound-auth").is_some());
    assert!(support::header(&response, "x-mcp-debug-oauth2-token").is_some());
    let _body = support::body_text(response).await;
}

#[tokio::test]
async fn a_resolved_per_server_auth_reaches_the_debug_header() {
    let mut ports = support::TestPorts::new();
    ports.servers = vec![support::server("team-one")];
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", TOOLS_CALL_BODY);
    request
        .headers_mut()
        .insert("x-litellm-mcp-debug", HeaderValue::from_static("true"));
    request
        .headers_mut()
        .insert("x-mcp-servers", HeaderValue::from_static("team-one"));
    request.headers_mut().insert(
        "x-test-server-auth",
        HeaderValue::from_static("Bearer server"),
    );
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        support::header(&response, "x-mcp-debug-auth-resolution").as_deref(),
        Some("per-request-header")
    );
    let _body = support::body_text(response).await;
}

#[tokio::test]
async fn a_modern_protocol_version_takes_the_modern_path() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", MODERN_TOOLS_LIST_BODY);
    request.headers_mut().insert(
        "mcp-protocol-version",
        HeaderValue::from_static("2026-07-28"),
    );
    request
        .headers_mut()
        .insert("mcp-method", HeaderValue::from_static("tools/list"));
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        support::header(&response, "content-type").as_deref(),
        Some("application/json")
    );
    assert!(support::header(&response, "mcp-session-id").is_none());
    let body: JsonValue = serde_json::from_str(&support::body_text(response).await)
        .expect("the modern tools/list answer");
    assert_eq!(body["id"], 7_i64);
    assert!(body["result"]["tools"].is_array(), "{body}");
}

#[tokio::test]
async fn an_initialize_registers_the_owner_and_the_client_info() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, DEFAULT_API_KEY).await;
    let registry = transport.registry();
    assert_eq!(
        registry.owner_of(&id),
        Some(support::owner(DEFAULT_API_KEY))
    );
    assert!(registry.session_auth(&id).is_some());
    let report = registry.sessions_report(registry.clock.now());
    let session = report.sessions.first().expect("the session in the report");
    assert_eq!(session.client_name.as_deref(), Some("test-client"));
    assert_eq!(session.client_version.as_deref(), Some("1.0"));
}

#[tokio::test]
async fn the_session_auth_carries_the_admitted_caller() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let mut request = support::post("/mcp/", INITIALIZE_BODY);
    request
        .headers_mut()
        .insert("x-test-oauth2", HeaderValue::from_static("Bearer oauth"));
    request.headers_mut().insert(
        "x-test-server-auth",
        HeaderValue::from_static("Bearer server"),
    );
    let response = support::send(&router, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = support::header(&response, "mcp-session-id").expect("the session id");
    let _body = support::body_text(response).await;
    let stored = transport
        .registry()
        .session_auth(&id)
        .expect("the stored session auth")
        .snapshot();
    assert!(stored.user_api_key_auth.is_some());
    assert_eq!(stored.client_ip.as_deref(), Some(TEST_IP));
    let oauth2 = stored.oauth2_headers.expect("the oauth2 headers");
    assert_eq!(
        oauth2.get("authorization").map(ExposeSecret::expose_secret),
        Some("Bearer oauth")
    );
    let server = stored
        .mcp_server_auth_headers
        .get("team-one")
        .expect("the server auth headers");
    assert_eq!(
        server.get("authorization").map(ExposeSecret::expose_secret),
        Some("Bearer server")
    );
}

#[tokio::test]
async fn a_foreign_session_id_is_refused_and_the_session_survives() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, "sk-owner").await;
    let refused = support::send(
        &router,
        support::post_with("/mcp/", TOOLS_LIST_BODY, Some(&id), "sk-other"),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        support::body_text(refused).await,
        r#"{"error":"Forbidden","details":"mcp-session-id is bound to a different caller."}"#
    );
    assert_eq!(
        transport.registry().owner_of(&id),
        Some(support::owner("sk-owner"))
    );
    assert!(transport.stateful.has_session(&id));
    let allowed = support::send(
        &router,
        support::post_with("/mcp/", TOOLS_LIST_BODY, Some(&id), "sk-owner"),
    )
    .await;
    assert_eq!(allowed.status(), StatusCode::OK);
    let _body = support::body_text(allowed).await;
}

#[tokio::test]
async fn a_stale_session_id_is_stripped_or_answered() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let stale = "0123456789abcdef0123456789abcdef";
    let stripped = support::send(
        &router,
        support::post_with("/mcp/", TOOLS_LIST_BODY, Some(stale), DEFAULT_API_KEY),
    )
    .await;
    assert_eq!(stripped.status(), StatusCode::OK);
    assert!(support::header(&stripped, "mcp-session-id").is_none());
    let _body = support::body_text(stripped).await;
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

async fn initialize_until_the_cap(router: &Router, api_key: &str) -> Vec<String> {
    let mut ids = Vec::with_capacity(MAX_SESSIONS_PER_OWNER);
    for _turn in 0..MAX_SESSIONS_PER_OWNER {
        ids.push(support::initialize(router, api_key).await);
    }
    ids
}

fn begin_requests(registry: &SessionRegistry, ids: &[String]) -> Vec<RequestGuard> {
    let mut guards = Vec::with_capacity(ids.len());
    for id in ids {
        guards.push(registry.begin_request(id));
    }
    guards
}

#[tokio::test]
async fn the_session_cap_answers_429_when_every_owned_session_is_in_flight() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let ids = initialize_until_the_cap(&router, DEFAULT_API_KEY).await;
    let registry = transport.registry();
    let guards = begin_requests(&registry, &ids);
    let response = support::send(&router, support::post("/mcp/", INITIALIZE_BODY)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        support::body_text(response).await,
        r#"{"error":"Too Many Requests","details":"Too many active MCP sessions for this caller."}"#
    );
    drop(guards);
}

#[tokio::test(start_paused = true)]
async fn a_jsonrpc_response_post_skips_the_session_lock() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, DEFAULT_API_KEY).await;
    let lock = transport.registry().session_lock(&id);
    let _held = lock.lock_owned().await;
    let request = support::post_with("/mcp/", JSONRPC_RESPONSE_BODY, Some(&id), DEFAULT_API_KEY);
    let response = timeout(Duration::from_secs(5), support::send(&router, request))
        .await
        .expect("the response POST skips the lock");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let _body = support::body_text(response).await;
}

#[tokio::test(start_paused = true)]
async fn the_session_lock_serializes_post_and_delete() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, DEFAULT_API_KEY).await;
    let lock = transport.registry().session_lock(&id);
    let held = lock.lock_owned().await;
    let post_request = support::post_with("/mcp/", TOOLS_LIST_BODY, Some(&id), DEFAULT_API_KEY);
    let mut post = Box::pin(support::send(&router, post_request));
    let early = timeout(Duration::from_millis(1), &mut post).await;
    assert!(early.is_err(), "the POST waits for the session lock");
    let delete_request = support::delete("/mcp/", &id, DEFAULT_API_KEY);
    let mut deletion = Box::pin(support::send(&router, delete_request));
    let early_delete = timeout(Duration::from_millis(1), &mut deletion).await;
    assert!(
        early_delete.is_err(),
        "the DELETE waits for the session lock"
    );
    drop(held);
    let response = post.await;
    assert_eq!(response.status(), StatusCode::OK);
    let _post_body = support::body_text(response).await;
    let deleted = deletion.await;
    assert_eq!(deleted.status(), StatusCode::OK);
    let _delete_body = support::body_text(deleted).await;
}

#[tokio::test]
async fn in_flight_requests_and_last_seen_settle_on_success() {
    let ports = support::TestPorts::new();
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, DEFAULT_API_KEY).await;
    let registry = transport.registry();
    let fresh = registry.sessions_report(registry.clock.now());
    let fresh_row = fresh.sessions.first().expect("the session in the report");
    assert_eq!(fresh_row.in_flight_requests, 0);
    sleep(Duration::from_millis(200)).await;
    let success = support::send(
        &router,
        support::post_with("/mcp/", TOOLS_LIST_BODY, Some(&id), DEFAULT_API_KEY),
    )
    .await;
    assert_eq!(success.status(), StatusCode::OK);
    let _success_body = support::body_text(success).await;
    let report = registry.sessions_report(registry.clock.now());
    let row = report.sessions.first().expect("the session in the report");
    assert_eq!(row.in_flight_requests, 0);
    assert!(row.idle_seconds < 0.15_f64, "{}", row.idle_seconds);
}

#[tokio::test]
async fn in_flight_requests_and_last_seen_settle_on_error() {
    let ports = support::TestPorts::new();
    let fail_allowed = Arc::clone(&ports.fail_allowed);
    let transport = support::transport(ports);
    let router = support::router(&transport);
    let id = support::initialize(&router, DEFAULT_API_KEY).await;
    let registry = transport.registry();
    sleep(Duration::from_millis(200)).await;
    fail_allowed.store(true, Ordering::Relaxed);
    let failure = support::send(
        &router,
        support::post_with("/mcp/", TOOLS_LIST_BODY, Some(&id), DEFAULT_API_KEY),
    )
    .await;
    assert_eq!(failure.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        support::body_text(failure).await,
        r#"{"detail":"allowed servers failed"}"#
    );
    let report = registry.sessions_report(registry.clock.now());
    let row = report.sessions.first().expect("the session in the report");
    assert_eq!(row.in_flight_requests, 0);
    assert!(row.idle_seconds < 0.15_f64, "{}", row.idle_seconds);
}
