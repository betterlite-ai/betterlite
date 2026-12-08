#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::pending;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolset, MCPToolsetStorageError, ToolsetLookup,
};
use betterlite_config::sections::settings::JsonValue;
use bytes::Bytes;
use futures_util::Stream;
use futures_util::stream;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::handler::{MCP_HEADER_TIMEOUT, McpStreamHandler, relay_mcp_response};
use super::lookups::{
    DEFAULT_MCP_ACCESS_GROUP_NEGATIVE_CACHE_TTL, DEFAULT_MCP_NAMESPACE_CSV_MAX_TOKENS,
    McpPathLookups, is_access_group_cached, resolve_csv_tokens,
};
use super::{McpPathRoutesState, routes};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_handler::McpForwardScope;

#[derive(Clone)]
enum HandlerAnswer {
    Answer { status: u16, body: &'static str },
    Failing,
    Pending,
    Streaming { chunks: &'static [&'static str] },
    Guarded { signal: Arc<AtomicBool> },
}

#[derive(Debug, Clone, Eq, PartialEq)]
enum ScopeKind {
    None,
    Proxy,
    Toolset(String),
}

impl From<McpForwardScope> for ScopeKind {
    fn from(scope: McpForwardScope) -> Self {
        match scope {
            McpForwardScope::None => Self::None,
            McpForwardScope::Proxy => Self::Proxy,
            McpForwardScope::Toolset(toolset_id) => Self::Toolset(toolset_id),
        }
    }
}

#[derive(Debug, Clone)]
struct ForwardCall {
    rewritten_path: String,
    original_path: Option<String>,
    scope: ScopeKind,
    body: String,
}

#[derive(Clone)]
struct FakeHandler {
    answer: HandlerAnswer,
    calls: Arc<Mutex<Vec<ForwardCall>>>,
}

impl FakeHandler {
    fn answering(answer: HandlerAnswer) -> Self {
        Self {
            answer,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn forwarded(&self) -> Vec<ForwardCall> {
        self.calls.lock().unwrap().clone()
    }
}

// The handler's answer dies before its EOF unless the body iterator drops it, as LiteLLM's finally does
struct GuardedStream {
    signal: Arc<AtomicBool>,
    frames: Vec<Result<Bytes, io::Error>>,
}

impl Stream for GuardedStream {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Poll::Ready(this.frames.pop())
    }
}

impl Drop for GuardedStream {
    fn drop(&mut self) {
        self.signal.store(true, Ordering::SeqCst);
    }
}

fn plain_response(status: u16, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap();
    response
}

fn stream_response(chunks: &[&'static str]) -> Response<Body> {
    let frames: Vec<Result<Bytes, io::Error>> = chunks
        .iter()
        .copied()
        .map(|chunk| Ok(Bytes::from_static(chunk.as_bytes())))
        .collect();
    let mut response = Response::new(Body::from_stream(stream::iter(frames)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
}

fn guarded_response(signal: &Arc<AtomicBool>) -> Response<Body> {
    let frames = vec![Ok::<Bytes, io::Error>(Bytes::from_static(b"chunk"))];
    let body = Body::from_stream(GuardedStream {
        signal: Arc::clone(signal),
        frames,
    });
    Response::new(body)
}

fn refusal() -> McpHttpError {
    McpHttpError {
        status: 400,
        detail: JsonValue::String("handler refused".to_owned()),
        headers: Vec::new(),
    }
}

#[async_trait]
impl McpStreamHandler for FakeHandler {
    async fn forward(
        &self,
        request: Request<Body>,
        rewritten_path: &str,
        original_path: Option<&str>,
        scope: McpForwardScope,
    ) -> Result<Response<Body>, McpHttpError> {
        let bytes = to_bytes(request.into_body(), usize::MAX).await.unwrap();
        let call = ForwardCall {
            rewritten_path: rewritten_path.to_owned(),
            original_path: original_path.map(str::to_owned),
            scope: ScopeKind::from(scope),
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        };
        self.calls.lock().unwrap().push(call);
        match &self.answer {
            HandlerAnswer::Answer { status, body } => Ok(plain_response(*status, *body)),
            HandlerAnswer::Failing => Err(refusal()),
            HandlerAnswer::Pending => pending().await,
            HandlerAnswer::Streaming { chunks } => Ok(stream_response(chunks)),
            HandlerAnswer::Guarded { signal } => Ok(guarded_response(signal)),
        }
    }
}

#[derive(Clone, Default)]
struct LookupLog {
    servers: Arc<Mutex<Vec<(String, Option<String>)>>>,
    toolsets: Arc<Mutex<Vec<String>>>,
    groups: Arc<Mutex<Vec<Vec<String>>>>,
    cache_reads: Arc<Mutex<Vec<String>>>,
    stores: Arc<Mutex<Vec<(String, bool, f64)>>>,
}

#[derive(Clone)]
struct FakeLookups {
    servers: BTreeMap<String, Option<String>>,
    database: bool,
    toolsets: BTreeMap<String, String>,
    toolset_failure: bool,
    access_groups: BTreeSet<String>,
    cache: Arc<Mutex<BTreeMap<String, bool>>>,
    log: LookupLog,
    management_ttl: f64,
    client_ip: Option<String>,
}

impl FakeLookups {
    fn new() -> Self {
        Self {
            servers: BTreeMap::new(),
            database: true,
            toolsets: BTreeMap::new(),
            toolset_failure: false,
            access_groups: BTreeSet::new(),
            cache: Arc::new(Mutex::new(BTreeMap::new())),
            log: LookupLog::default(),
            management_ttl: 60.0,
            client_ip: None,
        }
    }

    fn with_server(mut self, name: &str) -> Self {
        self.servers.insert(name.to_owned(), None);
        self
    }

    fn with_servers(mut self, names: &[&str]) -> Self {
        self.servers
            .extend(names.iter().map(|name| (String::from(*name), None)));
        self
    }

    fn with_named_servers(mut self, names: &[String]) -> Self {
        self.servers
            .extend(names.iter().map(|name| (name.clone(), None)));
        self
    }

    fn with_private_server(mut self, name: &str, ip: &str) -> Self {
        self.servers.insert(name.to_owned(), Some(ip.to_owned()));
        self
    }

    fn with_toolset(mut self, name: &str, toolset_id: &str) -> Self {
        self.toolsets.insert(name.to_owned(), toolset_id.to_owned());
        self
    }

    fn with_access_group(mut self, name: &str) -> Self {
        self.access_groups.insert(name.to_owned());
        self
    }

    fn with_management_ttl(mut self, ttl: f64) -> Self {
        self.management_ttl = ttl;
        self
    }

    fn with_cached_group(self, name: &str, exists: bool) -> Self {
        let key = format!("mcp_access_group_exists:{name}");
        self.cache.lock().unwrap().insert(key, exists);
        self
    }

    fn server_calls(&self) -> Vec<(String, Option<String>)> {
        self.log.servers.lock().unwrap().clone()
    }

    fn toolset_calls(&self) -> Vec<String> {
        self.log.toolsets.lock().unwrap().clone()
    }

    fn group_calls(&self) -> Vec<Vec<String>> {
        self.log.groups.lock().unwrap().clone()
    }

    fn cache_reads(&self) -> Vec<String> {
        self.log.cache_reads.lock().unwrap().clone()
    }

    fn stores(&self) -> Vec<(String, bool, f64)> {
        self.log.stores.lock().unwrap().clone()
    }
}

fn stored_toolset(toolset_id: &str, toolset_name: &str) -> MCPToolset {
    MCPToolset {
        toolset_id: toolset_id.to_owned(),
        toolset_name: toolset_name.to_owned(),
        description: None,
        tools: Vec::new(),
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

#[async_trait]
impl McpPathLookups for FakeLookups {
    async fn server_by_name(&self, name: &str, client_ip: Option<&str>) -> bool {
        self.log
            .servers
            .lock()
            .unwrap()
            .push((name.to_owned(), client_ip.map(str::to_owned)));
        match self.servers.get(name) {
            Some(None) => true,
            Some(Some(required)) => client_ip == Some(required.as_str()),
            None => false,
        }
    }

    fn has_database(&self) -> bool {
        self.database
    }

    async fn toolset_by_name_cached(&self, name: &str) -> ToolsetLookup {
        self.log.toolsets.lock().unwrap().push(name.to_owned());
        if self.toolset_failure {
            let source = serde_json::from_str::<BTreeMap<String, String>>("{").unwrap_err();
            return Err(MCPToolsetStorageError::Tools(source));
        }
        Ok(self
            .toolsets
            .get(name)
            .map(|toolset_id| stored_toolset(toolset_id, name)))
    }

    async fn servers_from_access_groups(&self, access_groups: &[String]) -> Vec<String> {
        self.log.groups.lock().unwrap().push(access_groups.to_vec());
        access_groups
            .iter()
            .filter(|group| self.access_groups.contains(*group))
            .map(|group| format!("server-of-{group}"))
            .collect()
    }

    async fn cached_access_group(&self, key: &str) -> Option<bool> {
        self.log.cache_reads.lock().unwrap().push(key.to_owned());
        self.cache.lock().unwrap().get(key).copied()
    }

    async fn store_access_group(&self, key: &str, exists: bool, ttl_secs: f64) {
        self.log
            .stores
            .lock()
            .unwrap()
            .push((key.to_owned(), exists, ttl_secs));
        self.cache.lock().unwrap().insert(key.to_owned(), exists);
    }

    fn management_object_ttl(&self) -> f64 {
        self.management_ttl
    }

    fn client_ip(&self, _parts: &Parts) -> Option<String> {
        self.client_ip.clone()
    }
}

struct Harness {
    handler: FakeHandler,
    lookups: FakeLookups,
}

impl Harness {
    fn new() -> Self {
        Self {
            handler: FakeHandler::answering(HandlerAnswer::Answer {
                status: 200,
                body: "ok",
            }),
            lookups: FakeLookups::new(),
        }
    }

    fn with_server(mut self, name: &str) -> Self {
        self.lookups = self.lookups.with_server(name);
        self
    }

    fn with_private_server(mut self, name: &str, ip: &str) -> Self {
        self.lookups = self.lookups.with_private_server(name, ip);
        self
    }

    fn with_toolset(mut self, name: &str, toolset_id: &str) -> Self {
        self.lookups = self.lookups.with_toolset(name, toolset_id);
        self
    }

    fn with_access_group(mut self, name: &str) -> Self {
        self.lookups = self.lookups.with_access_group(name);
        self
    }

    fn without_database(mut self) -> Self {
        self.lookups.database = false;
        self
    }

    fn with_client_ip(mut self, ip: &str) -> Self {
        self.lookups.client_ip = Some(ip.to_owned());
        self
    }

    fn failing_toolset_lookup(mut self) -> Self {
        self.lookups.toolset_failure = true;
        self
    }

    fn router(&self) -> Router {
        routes(McpPathRoutesState {
            handler: Arc::new(self.handler.clone()),
            lookups: Arc::new(self.lookups.clone()),
        })
    }

    fn forwarded(&self) -> Vec<ForwardCall> {
        self.handler.forwarded()
    }
}

fn request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn send(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: bytes.to_vec(),
    }
}

struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }

    fn detail(&self) -> String {
        let body: DetailBody = serde_json::from_slice(&self.body).unwrap();
        body.detail
    }
}

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[test]
fn the_csv_cap_is_litellms_sixteen_tokens() {
    assert_eq!(DEFAULT_MCP_NAMESPACE_CSV_MAX_TOKENS, 16);
}

#[test]
fn the_negative_access_group_ttl_is_litellms_ten_seconds() {
    assert_eq!(DEFAULT_MCP_ACCESS_GROUP_NEGATIVE_CACHE_TTL, 10.0);
}

#[test]
fn the_header_wait_is_litellms_thirty_seconds() {
    assert_eq!(MCP_HEADER_TIMEOUT, Duration::from_secs(30));
}

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[case::options("OPTIONS")]
#[case::head("HEAD")]
#[tokio::test]
async fn proxy_route_takes_every_method(#[case] method: &str) {
    let harness = Harness::new();
    let reply = send(harness.router(), request(method, "/mcp/proxy", "payload")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp");
    assert_eq!(forwarded[0].original_path.as_deref(), Some("/mcp/proxy"));
    assert_eq!(forwarded[0].scope, ScopeKind::Proxy);
    assert_eq!(forwarded[0].body, "payload");
}

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[case::options("OPTIONS")]
#[case::head("HEAD")]
#[tokio::test]
async fn aggregate_route_takes_every_method(#[case] method: &str) {
    let harness = Harness::new();
    let reply = send(harness.router(), request(method, "/mcp", "payload")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp");
    assert_eq!(forwarded[0].original_path.as_deref(), Some("/mcp"));
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert_eq!(forwarded[0].body, "payload");
}

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[case::options("OPTIONS")]
#[case::head("HEAD")]
#[tokio::test]
async fn toolset_route_takes_every_method(#[case] method: &str) {
    let harness = Harness::new().with_toolset("work", "ts-1");
    let reply = send(
        harness.router(),
        request(method, "/toolset/work/mcp", "payload"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp");
    assert!(forwarded[0].original_path.is_none());
    assert_eq!(forwarded[0].scope, ScopeKind::Toolset(String::from("ts-1")));
    assert_eq!(forwarded[0].body, "payload");
}

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[case::options("OPTIONS")]
#[case::head("HEAD")]
#[tokio::test]
async fn named_route_takes_every_method(#[case] method: &str) {
    let harness = Harness::new().with_server("alpha");
    let reply = send(harness.router(), request(method, "/alpha/mcp", "payload")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp/alpha");
    assert_eq!(forwarded[0].original_path.as_deref(), Some("/alpha/mcp"));
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert_eq!(forwarded[0].body, "payload");
}

#[rstest]
#[case::trace("TRACE")]
#[case::connect("CONNECT")]
#[tokio::test]
async fn other_methods_answer_method_not_allowed(#[case] method: &str) {
    let harness = Harness::new().with_server("alpha");
    let reply = send(harness.router(), request(method, "/mcp", "payload")).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn toolset_route_without_a_database_answers_503() {
    let harness = Harness::new()
        .without_database()
        .with_toolset("work", "ts-1");
    let reply = send(harness.router(), request("POST", "/toolset/work/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.detail(), "Database not available");
    assert!(harness.lookups.toolset_calls().is_empty());
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn toolset_route_answers_404_for_an_unknown_toolset() {
    let harness = Harness::new();
    let reply = send(
        harness.router(),
        request("POST", "/toolset/missing/mcp", "{}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.detail(), "Toolset 'missing' not found");
    assert_eq!(
        harness.lookups.toolset_calls(),
        vec![String::from("missing")]
    );
}

#[tokio::test]
async fn toolset_route_answers_500_when_the_lookup_fails() {
    let harness = Harness::new().failing_toolset_lookup();
    let reply = send(harness.router(), request("POST", "/toolset/work/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail(), "Internal server error");
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn toolset_route_forwards_to_mcp_in_the_toolset_scope() {
    let harness = Harness::new().with_toolset("work", "ts-1");
    let reply = send(
        harness.router(),
        request("POST", "/toolset/work/mcp", "payload"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp");
    assert!(forwarded[0].original_path.is_none());
    assert_eq!(forwarded[0].scope, ScopeKind::Toolset(String::from("ts-1")));
    assert_eq!(forwarded[0].body, "payload");
}

#[tokio::test]
async fn a_registered_server_forwards_to_the_named_path() {
    let harness = Harness::new().with_server("alpha");
    let reply = send(harness.router(), request("POST", "/alpha/mcp", "payload")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text(), "ok");
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp/alpha");
    assert_eq!(forwarded[0].original_path.as_deref(), Some("/alpha/mcp"));
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert_eq!(forwarded[0].body, "payload");
    assert!(harness.lookups.toolset_calls().is_empty());
}

#[tokio::test]
async fn a_server_lookup_receives_the_client_ip() {
    let harness = Harness::new()
        .with_private_server("remote", "203.0.113.7")
        .with_client_ip("203.0.113.7");
    let reply = send(harness.router(), request("POST", "/remote/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        harness.lookups.server_calls(),
        vec![(String::from("remote"), Some(String::from("203.0.113.7")))]
    );
}

#[tokio::test]
async fn a_server_hidden_from_the_client_ip_is_not_resolved() {
    let harness = Harness::new()
        .with_private_server("remote", "203.0.113.7")
        .with_client_ip("198.51.100.9");
    let reply = send(harness.router(), request("POST", "/remote/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail(),
        "MCP server, toolset, or access group 'remote' not found"
    );
    assert_eq!(
        harness.lookups.server_calls(),
        vec![(String::from("remote"), Some(String::from("198.51.100.9")))]
    );
}

#[tokio::test]
async fn a_csv_segment_forwards_its_resolved_names() {
    let harness = Harness::new().with_server("alpha").with_server("beta");
    let reply = send(harness.router(), request("POST", "/alpha,beta/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp/alpha,beta");
    assert_eq!(
        forwarded[0].original_path.as_deref(),
        Some("/alpha,beta/mcp")
    );
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert!(harness.lookups.toolset_calls().is_empty());
}

#[tokio::test]
async fn an_unresolved_csv_segment_answers_404_before_any_toolset_lookup() {
    let harness = Harness::new().with_toolset("x", "ts-x");
    let reply = send(harness.router(), request("POST", "/x,ghost/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail(),
        "No MCP server, toolset, or access group in 'x,ghost' resolved to a known target"
    );
    assert!(harness.lookups.toolset_calls().is_empty());
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn a_toolset_name_forwards_to_mcp_in_the_toolset_scope() {
    let harness = Harness::new().with_toolset("work", "ts-9");
    let reply = send(harness.router(), request("POST", "/work/mcp", "payload")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp");
    assert_eq!(forwarded[0].original_path.as_deref(), Some("/work/mcp"));
    assert_eq!(forwarded[0].scope, ScopeKind::Toolset(String::from("ts-9")));
    assert_eq!(forwarded[0].body, "payload");
    assert!(harness.lookups.cache_reads().is_empty());
}

#[tokio::test]
async fn an_access_group_forwards_to_the_named_path() {
    let harness = Harness::new().with_access_group("team");
    let reply = send(harness.router(), request("POST", "/team/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].rewritten_path, "/mcp/team");
    assert_eq!(forwarded[0].original_path.as_deref(), Some("/team/mcp"));
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert_eq!(harness.lookups.toolset_calls(), vec![String::from("team")]);
}

#[tokio::test]
async fn an_unknown_name_answers_404() {
    let harness = Harness::new();
    let reply = send(harness.router(), request("POST", "/ghost/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail(),
        "MCP server, toolset, or access group 'ghost' not found"
    );
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn a_named_toolset_lookup_failure_answers_500() {
    let harness = Harness::new().failing_toolset_lookup();
    let reply = send(harness.router(), request("POST", "/work/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail(), "Internal server error");
    assert!(harness.forwarded().is_empty());
}

#[tokio::test]
async fn a_named_route_without_a_database_skips_the_toolset_lookup() {
    let harness = Harness::new()
        .without_database()
        .with_toolset("work", "ts-1");
    let reply = send(harness.router(), request("POST", "/work/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(harness.lookups.toolset_calls().is_empty());
    assert_eq!(
        harness.lookups.group_calls(),
        vec![vec![String::from("work")]]
    );
}

#[tokio::test]
async fn a_registered_server_wins_over_a_toolset_and_a_group() {
    let harness = Harness::new()
        .with_server("dual")
        .with_toolset("dual", "ts-dual")
        .with_access_group("dual");
    let reply = send(harness.router(), request("POST", "/dual/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded[0].rewritten_path, "/mcp/dual");
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert!(harness.lookups.toolset_calls().is_empty());
    assert!(harness.lookups.cache_reads().is_empty());
}

#[tokio::test]
async fn a_literal_comma_server_name_wins_over_token_resolution() {
    let harness = Harness::new().with_server("alpha,beta");
    let reply = send(harness.router(), request("POST", "/alpha,beta/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded[0].rewritten_path, "/mcp/alpha,beta");
    assert_eq!(forwarded[0].scope, ScopeKind::None);
    assert_eq!(harness.lookups.server_calls().len(), 1);
    assert!(harness.lookups.cache_reads().is_empty());
}

#[tokio::test]
async fn a_toolset_wins_over_an_access_group_with_the_same_name() {
    let harness = Harness::new()
        .with_toolset("both", "ts-both")
        .with_access_group("both");
    let reply = send(harness.router(), request("POST", "/both/mcp", "{}")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let forwarded = harness.forwarded();
    assert_eq!(forwarded[0].rewritten_path, "/mcp");
    assert_eq!(
        forwarded[0].scope,
        ScopeKind::Toolset(String::from("ts-both"))
    );
    assert!(harness.lookups.cache_reads().is_empty());
}

#[rstest]
#[case::trimmed(" a , b ", &["a", "b"])]
#[case::duplicates("a,a,b", &["a", "b"])]
#[case::order("b,a", &["b", "a"])]
#[case::unknown_dropped("a,zzz", &["a"])]
#[case::empty_pieces("a,,b", &["a", "b"])]
#[case::only_commas(",,", &[])]
#[tokio::test]
async fn csv_tokens_are_trimmed_deduped_and_filtered(
    #[case] segment: &str,
    #[case] expected: &[&str],
) {
    let lookups = FakeLookups::new().with_servers(&["a", "b"]);
    let resolved = resolve_csv_tokens(segment, None, &lookups).await;
    let wanted: Vec<String> = expected.iter().map(|name| String::from(*name)).collect();
    assert_eq!(resolved, wanted);
}

#[tokio::test]
async fn csv_dedup_is_case_sensitive() {
    let lookups = FakeLookups::new().with_servers(&["MyGroup", "mygroup"]);
    let resolved = resolve_csv_tokens("MyGroup,mygroup,MyGroup", None, &lookups).await;
    assert_eq!(
        resolved,
        vec![String::from("MyGroup"), String::from("mygroup")]
    );
}

#[tokio::test]
async fn empty_csv_pieces_are_not_looked_up() {
    let lookups = FakeLookups::new();
    let resolved = resolve_csv_tokens(",,", None, &lookups).await;
    assert!(resolved.is_empty());
    assert!(lookups.server_calls().is_empty());
    assert!(lookups.cache_reads().is_empty());
}

#[tokio::test]
async fn csv_keeps_at_most_sixteen_tokens() {
    let names: Vec<String> = (0_u32..20).map(|number| format!("s{number}")).collect();
    let lookups = FakeLookups::new().with_named_servers(&names);
    let resolved = resolve_csv_tokens(&names.join(","), None, &lookups).await;
    assert_eq!(
        resolved,
        names[..DEFAULT_MCP_NAMESPACE_CSV_MAX_TOKENS].to_vec()
    );
    assert_eq!(
        lookups.server_calls().len(),
        DEFAULT_MCP_NAMESPACE_CSV_MAX_TOKENS
    );
}

#[tokio::test]
async fn csv_cap_counts_tokens_after_dedup() {
    let lookups = FakeLookups::new().with_servers(&["a", "b"]);
    let segment = format!("{},b", ["a"; 17].join(","));
    let resolved = resolve_csv_tokens(&segment, None, &lookups).await;
    assert_eq!(resolved, vec![String::from("a"), String::from("b")]);
}

#[tokio::test]
async fn csv_keeps_access_groups_in_input_order() {
    let lookups = FakeLookups::new()
        .with_server("alpha")
        .with_access_group("team");
    let resolved = resolve_csv_tokens("team,alpha", None, &lookups).await;
    assert_eq!(resolved, vec![String::from("team"), String::from("alpha")]);
    assert_eq!(
        lookups.stores(),
        vec![(String::from("mcp_access_group_exists:team"), true, 60.0_f64)]
    );
}

#[tokio::test]
async fn csv_server_lookup_receives_the_client_ip() {
    let lookups = FakeLookups::new().with_private_server("remote", "203.0.113.7");
    let resolved = resolve_csv_tokens("remote", Some("203.0.113.7"), &lookups).await;
    assert_eq!(resolved, vec![String::from("remote")]);
    assert_eq!(
        lookups.server_calls(),
        vec![(String::from("remote"), Some(String::from("203.0.113.7")))]
    );
}

#[tokio::test]
async fn a_known_access_group_is_cached_with_the_management_ttl() {
    let lookups = FakeLookups::new()
        .with_access_group("team")
        .with_management_ttl(123.0);
    assert!(is_access_group_cached("team", &lookups).await);
    assert_eq!(
        lookups.stores(),
        vec![(
            String::from("mcp_access_group_exists:team"),
            true,
            123.0_f64
        )]
    );
    assert!(is_access_group_cached("team", &lookups).await);
    assert_eq!(lookups.group_calls(), vec![vec![String::from("team")]]);
    assert_eq!(lookups.cache_reads().len(), 2);
}

#[tokio::test]
async fn an_unknown_access_group_is_cached_with_the_negative_ttl() {
    let lookups = FakeLookups::new().with_management_ttl(123.0);
    assert!(!is_access_group_cached("ghost", &lookups).await);
    assert_eq!(
        lookups.stores(),
        vec![(
            String::from("mcp_access_group_exists:ghost"),
            false,
            DEFAULT_MCP_ACCESS_GROUP_NEGATIVE_CACHE_TTL
        )]
    );
}

#[rstest]
#[case::cached_positive(true, false)]
#[case::cached_negative(false, true)]
#[tokio::test]
async fn a_cached_access_group_answer_is_trusted(#[case] cached: bool, #[case] group_exists: bool) {
    let mut lookups = FakeLookups::new();
    if group_exists {
        lookups.access_groups.insert(String::from("team"));
    }
    let cached_lookups = lookups.with_cached_group("team", cached);
    assert_eq!(
        is_access_group_cached("team", &cached_lookups).await,
        cached
    );
    assert!(cached_lookups.group_calls().is_empty());
    assert!(cached_lookups.stores().is_empty());
    assert_eq!(
        cached_lookups.cache_reads(),
        vec![String::from("mcp_access_group_exists:team")]
    );
}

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
