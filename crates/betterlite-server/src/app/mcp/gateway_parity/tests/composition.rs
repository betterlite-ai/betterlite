use std::collections::BTreeMap;
use std::fmt::Debug;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use betterlite_openai::stream::SseParser;
use futures_util::future::join;
use futures_util::{Stream, StreamExt as _, stream};
use rmcp::model::{CallToolResult, InitializeResult, JsonRpcResponse, ProtocolVersion, RequestId};
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::subscriber::set_default;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt as _};
use tracing_subscriber::{Registry, registry};

use super::support::{
    INITIALIZE, INITIALIZED, MASTER_KEY, Reply, Upstream, alpha, boot, mcp_post, send,
    serve_upstream,
};
use super::traces::{Message, Rig};
use crate::app::mcp::state::McpState;
use crate::app::mcp::{mount_public, start as start_area};

const LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
const CALL: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"alpha-echo","arguments":{"text":"orchid"}}}"#;
const DENIED: &str = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"alpha-echo","arguments":{"text":"orchid","times":2}}}"#;
const PING: &str = r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#;
const FINISHED: &str = r#""text":"orchid""#;
const FAILED: &str = r#""isError":true"#;
const DEBUG_HEADERS: [&str; 3] = [
    "x-mcp-debug-inbound-auth",
    "x-mcp-debug-oauth2-token",
    "x-mcp-debug-auth-resolution",
];
const WAIT: Duration = Duration::from_secs(30);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_registry() {
    let upstream = Arc::new(Upstream::default());
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let booted = boot(&alpha(address, ""), BTreeMap::new(), "").await;
    let area = McpState::shared(&booted.state);
    assert!(Arc::ptr_eq(&area, &McpState::shared(&booted.state)));
    assert!(Arc::ptr_eq(
        &area.core.registry,
        &booted.state.shared.mcp_registry
    ));
    booted.warmed().await;
    assert!(upstream.bodies("tools/call").is_empty());
    let cold = send(
        &booted.app,
        mcp_post("/mcp/", MASTER_KEY)
            .body(Body::from(CALL))
            .unwrap(),
    )
    .await;
    assert_eq!(cold.status, StatusCode::OK, "{}", cold.body);
    assert!(cold.body.contains(FINISHED), "{}", cold.body);
    assert!(!cold.body.contains(FAILED), "{}", cold.body);
    let calls = upstream.bodies("tools/call");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(calls[0].contains(r#""name":"echo""#), "{calls:?}");
    assert!(calls[0].contains(FINISHED), "{calls:?}");
    booted.stop(&mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_parameter_sends_no_call() {
    let upstream = Arc::new(Upstream::default());
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let allowed = r#","allowed_params":{"echo":["text"]}"#;
    let booted = boot(&alpha(address, allowed), BTreeMap::new(), "").await;
    booted.warmed().await;
    let denied = send(
        &booted.app,
        mcp_post("/mcp/", MASTER_KEY)
            .body(Body::from(DENIED))
            .unwrap(),
    )
    .await;
    assert_eq!(denied.status, StatusCode::OK, "{}", denied.body);
    assert!(denied.body.contains(FAILED), "{}", denied.body);
    assert!(upstream.bodies("tools/call").is_empty());
    let permitted = send(
        &booted.app,
        mcp_post("/mcp/", MASTER_KEY)
            .body(Body::from(CALL))
            .unwrap(),
    )
    .await;
    assert!(permitted.body.contains(FINISHED), "{}", permitted.body);
    assert_eq!(upstream.bodies("tools/call").len(), 1);
    booted.stop(&mut tasks).await;
}

// no response header, response body or upstream header carries the whole gateway key
fn assert_key_kept(debug: &Reply, upstream: &Upstream) {
    let leaked = debug
        .headers
        .values()
        .any(|value| value.to_str().unwrap_or_default().contains(MASTER_KEY));
    assert!(!leaked, "{:?}", debug.headers);
    assert!(!debug.body.contains(MASTER_KEY));
    let seen = upstream.seen.lock().unwrap();
    assert!(!seen.is_empty());
    let forwarded = seen.iter().any(|request| {
        request
            .headers
            .values()
            .any(|value| value.to_str().unwrap_or_default().contains(MASTER_KEY))
    });
    assert!(!forwarded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_headers_mask_the_key() {
    let upstream = Arc::new(Upstream::default());
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let booted = boot(&alpha(address, ""), BTreeMap::new(), "").await;
    booted.warmed().await;
    let plain = send(
        &booted.app,
        mcp_post("/mcp/", MASTER_KEY)
            .body(Body::from(LIST))
            .unwrap(),
    )
    .await;
    assert_eq!(plain.status, StatusCode::OK, "{}", plain.body);
    assert!(
        DEBUG_HEADERS
            .iter()
            .all(|name| !plain.headers.contains_key(*name))
    );
    let request = mcp_post("/mcp/", MASTER_KEY)
        .header("x-litellm-mcp-debug", "true")
        .body(Body::from(LIST))
        .unwrap();
    let debug = send(&booted.app, request).await;
    assert_eq!(debug.status, StatusCode::OK, "{}", debug.body);
    assert!(debug.body.contains("alpha-echo"), "{}", debug.body);
    assert!(
        DEBUG_HEADERS
            .iter()
            .all(|name| debug.headers.contains_key(*name)),
        "{:?}",
        debug.headers
    );
    assert_key_kept(&debug, &upstream);
    booted.stop(&mut tasks).await;
}

// the message of every event the test's thread emits, so a warning can be counted
struct WarningLog(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct MessageText(String);

impl Visit for MessageText {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for WarningLog {
    fn on_event(&self, event: &Event<'_>, _context: LayerContext<'_, Inner>) {
        let mut text = MessageText::default();
        event.record(&mut text);
        self.0.lock().unwrap().push(text.0);
    }
}

#[tokio::test]
async fn startup_warning_once() {
    let messages = Arc::new(Mutex::new(Vec::new()));
    let guard = set_default(registry().with(WarningLog(Arc::clone(&messages))));
    let lookup = BTreeMap::from([("MCP_TOOL_PREFIX_SEPARATOR".to_owned(), "::".to_owned())]);
    let booted = boot("", lookup, "").await;
    let _remounted = mount_public(Router::new(), &booted.state);
    start_area(&booted.state).await;
    let listed = send(
        &booted.app,
        mcp_post("/mcp/", MASTER_KEY)
            .body(Body::from(LIST))
            .unwrap(),
    )
    .await;
    drop(guard);
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let expected = "MCP_TOOL_PREFIX_SEPARATOR '::' violates SEP-986";
    let warned = messages
        .lock()
        .unwrap()
        .iter()
        .filter(|text| text.contains(expected))
        .count();
    assert_eq!(warned, 1);
    booted.stop(&mut JoinSet::new()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_current_request() {
    let rig = Rig::start().await;
    let first = rig.post(2, Message::Echo("orchid"), Some("first")).await;
    assert!(first.contains(FINISHED), "{first}");
    let second = rig.post(3, Message::Echo("iris"), Some("second")).await;
    assert!(second.contains(r#""text":"iris""#), "{second}");
    let failed = rig.post(4, Message::Denied, Some("denied")).await;
    assert!(failed.contains(FAILED), "{failed}");
    let clean = rig.post(5, Message::Echo("orchid"), None).await;
    assert!(clean.contains(FINISHED), "{clean}");
    let exported = rig.stop().await;
    exported.check_call(2, Some("first"));
    exported.check_call(3, Some("second"));
    exported.check_call(5, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_gateways_keep_their_own_exporters_until_shutdown() {
    let first = Rig::start().await;
    let second = Rig::start().await;
    let answer = first.post(7, Message::Echo("orchid"), Some("west")).await;
    assert!(answer.contains(FINISHED), "{answer}");
    let other = second.post(8, Message::Echo("iris"), Some("east")).await;
    assert!(other.contains(r#""text":"iris""#), "{other}");
    let west = first.stop().await;
    west.check_call(7, Some("west"));
    west.assert_missing(8);
    let last = second.post(9, Message::Echo("orchid"), None).await;
    assert!(last.contains(FINISHED), "{last}");
    let east = second.stop().await;
    east.check_call(8, Some("east"));
    east.check_call(9, None);
    east.assert_missing(7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_response_interleave() {
    let rig = Rig::start().await;
    let awaiting = rig.post(2, Message::Echo("wait-for-response"), Some("awaiting"));
    let respond = async {
        timeout(WAIT, rig.upstream.entered.notified())
            .await
            .unwrap();
        let accepted = rig.post(3, Message::Response, Some("response")).await;
        assert!(accepted.is_empty(), "{accepted}");
        rig.upstream.release.notify_one();
    };
    let (answer, ()) = join(awaiting, respond).await;
    assert!(answer.contains(r#""text":"wait-for-response""#), "{answer}");

    let pending = rig.post(4, Message::Echo("wait-for-response"), Some("cancelled"));
    let cancel = async {
        timeout(WAIT, rig.upstream.entered.notified())
            .await
            .unwrap();
        rig.post(5, Message::Cancel(4), None).await
    };
    let (abandoned, acknowledgement) = join(pending, cancel).await;
    assert!(acknowledgement.is_empty(), "{acknowledgement}");
    assert!(abandoned.contains("Request cancelled"), "{abandoned}");
    rig.upstream.release.notify_one();
    let clean = rig.post(6, Message::Echo("orchid"), None).await;
    assert!(clean.contains(FINISHED), "{clean}");
    let exported = rig.stop().await;
    exported.check_call(2, Some("awaiting"));
    exported.check_call(6, None);
}

// A response must end at an event boundary, even when the stream closes.
fn sse_events(body: Body) -> impl Stream<Item = Vec<u8>> + Unpin {
    let mut parser = SseParser::default();
    body.into_data_stream().flat_map(move |chunk| {
        let bytes = chunk.unwrap();
        stream::iter(parser.push(&bytes).unwrap())
    })
}

#[tokio::test]
async fn sse_frames_survive_split_utf8_and_require_a_terminator() {
    let chunks = [
        Ok::<_, std::convert::Infallible>(&b"data: \xc3"[..]),
        Ok(&b"\xa9\r\n\r\ndata: second\n\ndata: incomplete"[..]),
    ];
    let mut events = sse_events(Body::from_stream(stream::iter(chunks)));
    assert_eq!(events.next().await.unwrap(), "é".as_bytes());
    assert_eq!(events.next().await.unwrap(), b"second");
    assert_eq!(events.next().await, None);
}

// GET /mcp/sse on the booted application, read up to its endpoint event
async fn connect_sse(app: &Router) -> (impl Stream<Item = Vec<u8>> + Unpin, String) {
    let peer: SocketAddr = "127.0.0.1:41361".parse().unwrap();
    let connect = Request::get("/mcp/sse")
        .extension(ConnectInfo(peer))
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let opened = timeout(WAIT, app.clone().oneshot(connect))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.status(), StatusCode::OK);
    let mut events = sse_events(opened.into_body());
    let endpoint = timeout(WAIT, events.next()).await.unwrap().unwrap();
    let target = String::from_utf8(endpoint).unwrap();
    assert!(target.contains("?session_id="), "{target}");
    (events, target)
}

// the legacy message endpoint takes the message and answers on the open stream
async fn accepted(app: &Router, target: &str, body: &'static str) {
    let posted = send(
        app,
        mcp_post(target, MASTER_KEY).body(Body::from(body)).unwrap(),
    )
    .await;
    assert_eq!(posted.status, StatusCode::ACCEPTED, "{}", posted.body);
}

// the message endpoint refuses once the client's disconnect has drained its session
async fn refused(app: &Router, target: &str) -> String {
    let polling = async {
        loop {
            let after = send(
                app,
                mcp_post(target, MASTER_KEY).body(Body::from(PING)).unwrap(),
            )
            .await;
            if after.status == StatusCode::NOT_FOUND {
                break after.body;
            }
            yield_now().await;
        }
    };
    timeout(WAIT, polling).await.unwrap()
}

// rmcp 3.9 instruments the spawned service loop with serve_inner through transport.close().
// Its last span handle outlives removal of the session from the SSE transport's map.
struct SseLifetime(TaskTracker);

impl Layer<Registry> for SseLifetime {
    fn on_new_span(
        &self,
        attributes: &Attributes<'_>,
        id: &Id,
        context: LayerContext<'_, Registry>,
    ) {
        let metadata = attributes.metadata();
        if metadata.target() == "rmcp::service" && metadata.name() == "serve_inner" {
            let span = context.span(id).unwrap();
            span.extensions_mut().insert(self.0.token());
        }
    }
}

#[tokio::test]
async fn sse_session_lifetime() {
    let upstream = Arc::new(Upstream::default());
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let booted = boot(&alpha(address, ""), BTreeMap::new(), "").await;
    booted.warmed().await;
    let (mut events, target) = connect_sse(&booted.app).await;
    // Observe just this handshake on the single-thread runtime, before tools/call opens a peer.
    let guard = set_default(registry().with(SseLifetime(booted.sse_services.clone())));
    accepted(&booted.app, &target, INITIALIZE).await;
    let initialized = timeout(WAIT, events.next()).await.unwrap().unwrap();
    drop(guard);
    let init: JsonRpcResponse<InitializeResult> = serde_json::from_slice(&initialized).unwrap();
    assert_eq!(init.id, RequestId::Number(1));
    assert_eq!(init.result.protocol_version, ProtocolVersion::V_2025_06_18);
    accepted(&booted.app, &target, INITIALIZED).await;
    accepted(&booted.app, &target, CALL).await;
    let completed = timeout(WAIT, events.next()).await.unwrap().unwrap();
    let call: JsonRpcResponse<CallToolResult> = serde_json::from_slice(&completed).unwrap();
    assert_eq!(call.id, RequestId::Number(3));
    assert_ne!(call.result.is_error, Some(true));
    assert_eq!(call.result.content.len(), 1);
    assert_eq!(call.result.content[0].as_text().unwrap().text, "orchid");
    assert_eq!(booted.sse_services.len(), 1);
    drop(events);
    let drained = refused(&booted.app, &target).await;
    assert_eq!(drained, "Could not find session");
    booted.stop(&mut tasks).await;
}
