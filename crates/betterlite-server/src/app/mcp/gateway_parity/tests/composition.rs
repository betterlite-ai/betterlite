use std::collections::BTreeMap;
use std::fmt::Debug;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use opentelemetry::global;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;
use tracing::field::{Field, Visit};
use tracing::subscriber::set_default;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt as _};
use tracing_subscriber::registry;

use super::support::{
    Booted, INITIALIZE, INITIALIZED, MASTER_KEY, Upstream, alpha, boot, mcp_post, open_session,
    read_until, send, serve_upstream,
};
use crate::app::mcp::state::McpState;
use crate::app::mcp::{mount_public, start as start_area};

const LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
const CALL: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"alpha-echo","arguments":{"text":"orchid"}}}"#;
const DENIED: &str = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"alpha-echo","arguments":{"text":"orchid","times":2}}}"#;
const PING: &str = r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#;
const ECHO_FIELDS: &str = r#""name":"alpha-echo","arguments":{"text":"orchid"},"#;
const MISSING_FIELDS: &str = r#""name":"alpha-missing","arguments":{},"#;
const FINISHED: &str = r#""text":"orchid""#;
const FAILED: &str = r#""isError":true"#;
// the span id every message's own params._meta traceparent carries, which no server span may take as its parent
const META_SPAN: &str = "5f5f5f5f5f5f5f5f";
const WAIT: Duration = Duration::from_secs(30);

// the W3C parent one client request carries in its traceparent header
struct Parent {
    trace: &'static str,
    span: &'static str,
}

const FIRST: Parent = Parent {
    trace: "0af7651916cd43dd8448eb211c80319c",
    span: "b7ad6b7169203331",
};
const SECOND: Parent = Parent {
    trace: "4bf92f3577b34da6a3ce929d0e0e4736",
    span: "00f067aa0ba902b7",
};
const THIRD: Parent = Parent {
    trace: "a3ce929d0e0e47364bf92f3577b34da6",
    span: "1234567890abcdef",
};
const FOURTH: Parent = Parent {
    trace: "8448eb211c80319c0af7651916cd43dd",
    span: "fedcba0987654321",
};

// a JSON-RPC request whose params carry the message's own trace context
fn message(parent: &Parent, method: &str, fields: &str) -> String {
    let meta = format!(r#"{{"traceparent":"00-{}-{META_SPAN}-01"}}"#, parent.trace);
    format!(
        r#"{{"jsonrpc":"2.0","id":"{}","method":"{method}","params":{{{fields}"_meta":{meta}}}}}"#,
        parent.span
    )
}

// a POST on the live session whose HTTP request has its own remote parent
fn traced(session: &str, parent: &Parent, body: String) -> Request<Body> {
    let traceparent = format!("00-{}-{}-01", parent.trace, parent.span);
    mcp_post("/mcp/")
        .header("mcp-session-id", session)
        .header("traceparent", traceparent)
        .body(Body::from(body))
        .unwrap()
}

// the recording exporter behind the global provider the server span layer opens its spans on
fn recording() -> InMemorySpanExporter {
    let recorded = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(recorded.clone())
        .build();
    global::set_tracer_provider(provider);
    global::set_text_map_propagator(TraceContextPropagator::new());
    recorded
}

async fn traced_boot(upstream: &Arc<Upstream>, tasks: &mut JoinSet<()>) -> Booted {
    let address = serve_upstream(upstream, tasks).await;
    let gate = [("LITELLM_OTEL_V2", Some("true"))];
    let booted = temp_env::async_with_vars(gate, boot(&alpha(address, ""), BTreeMap::new())).await;
    booted.warmed().await;
    booted
}

// exactly one server span hangs under this request's remote parent, in that parent's trace
fn assert_rooted(spans: &[SpanData], parent: &Parent) {
    let children: Vec<&SpanData> = spans
        .iter()
        .filter(|span| span.parent_span_id.to_string() == parent.span)
        .collect();
    assert_eq!(children.len(), 1, "{} in {spans:?}", parent.span);
    let span = children[0];
    assert_eq!(span.name, "POST /mcp/");
    assert!(span.parent_span_is_remote);
    assert_eq!(span.span_context.trace_id().to_string(), parent.trace);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_registry() {
    let upstream = Upstream::open(false);
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let booted = boot(&alpha(address, ""), BTreeMap::new()).await;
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
        mcp_post("/mcp/").body(Body::from(CALL)).unwrap(),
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
    let upstream = Upstream::open(false);
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let allowed = r#","allowed_params":{"echo":["text"]}"#;
    let booted = boot(&alpha(address, allowed), BTreeMap::new()).await;
    booted.warmed().await;
    let denied = send(
        &booted.app,
        mcp_post("/mcp/").body(Body::from(DENIED)).unwrap(),
    )
    .await;
    assert_eq!(denied.status, StatusCode::OK, "{}", denied.body);
    assert!(denied.body.contains(FAILED), "{}", denied.body);
    assert!(upstream.bodies("tools/call").is_empty());
    let permitted = send(
        &booted.app,
        mcp_post("/mcp/").body(Body::from(CALL)).unwrap(),
    )
    .await;
    assert!(permitted.body.contains(FINISHED), "{}", permitted.body);
    assert_eq!(upstream.bodies("tools/call").len(), 1);
    booted.stop(&mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_headers_mask_the_key() {
    let upstream = Upstream::open(false);
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let booted = boot(&alpha(address, ""), BTreeMap::new()).await;
    booted.warmed().await;
    let plain = send(
        &booted.app,
        mcp_post("/mcp/").body(Body::from(LIST)).unwrap(),
    )
    .await;
    assert_eq!(plain.status, StatusCode::OK, "{}", plain.body);
    assert!(!plain.headers.contains_key("x-mcp-debug-inbound-auth"));
    let request = mcp_post("/mcp/")
        .header("x-litellm-mcp-debug", "true")
        .body(Body::from(LIST))
        .unwrap();
    let debug = send(&booted.app, request).await;
    assert_eq!(debug.status, StatusCode::OK, "{}", debug.body);
    assert!(debug.body.contains("alpha-echo"), "{}", debug.body);
    for name in [
        "x-mcp-debug-inbound-auth",
        "x-mcp-debug-oauth2-token",
        "x-mcp-debug-auth-resolution",
    ] {
        assert!(debug.headers.contains_key(name), "{name}");
    }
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
    drop(seen);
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
    let booted = boot("", lookup).await;
    let _remounted = mount_public(Router::new(), &booted.state);
    start_area(&booted.state).await;
    let listed = send(
        &booted.app,
        mcp_post("/mcp/").body(Body::from(LIST)).unwrap(),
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
    let recorded = recording();
    let upstream = Upstream::open(false);
    let mut tasks = JoinSet::new();
    let booted = traced_boot(&upstream, &mut tasks).await;
    let session = open_session(&booted.app).await;
    for parent in [&FIRST, &SECOND] {
        let body = message(parent, "tools/list", "");
        let listed = send(&booted.app, traced(&session, parent, body)).await;
        assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
        assert!(listed.body.contains("alpha-echo"), "{}", listed.body);
    }
    let missing = message(&THIRD, "tools/call", MISSING_FIELDS);
    let failed = send(&booted.app, traced(&session, &THIRD, missing)).await;
    assert_eq!(failed.status, StatusCode::OK, "{}", failed.body);
    assert!(!failed.body.contains(FINISHED), "{}", failed.body);
    let echo = message(&FOURTH, "tools/call", ECHO_FIELDS);
    let after = send(&booted.app, traced(&session, &FOURTH, echo)).await;
    assert!(after.body.contains(FINISHED), "{}", after.body);
    let spans = recorded.get_finished_spans().unwrap();
    for parent in [&FIRST, &SECOND, &THIRD, &FOURTH] {
        assert_rooted(&spans, parent);
    }
    assert!(
        spans
            .iter()
            .all(|span| span.parent_span_id.to_string() != META_SPAN)
    );
    booted.stop(&mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trace_response_interleave() {
    let recorded = recording();
    let upstream = Upstream::open(true);
    let mut tasks = JoinSet::new();
    let booted = traced_boot(&upstream, &mut tasks).await;
    let session = open_session(&booted.app).await;
    let mut calls = JoinSet::new();
    let awaiting = traced(&session, &FIRST, message(&FIRST, "tools/call", ECHO_FIELDS));
    let first_app = booted.app.clone();
    calls.spawn(async move { send(&first_app, awaiting).await });
    timeout(WAIT, upstream.entered.notified()).await.unwrap();
    let reply = format!(
        r#"{{"jsonrpc":"2.0","id":"{}","result":{{}}}}"#,
        SECOND.span
    );
    let answered = send(&booted.app, traced(&session, &SECOND, reply)).await;
    assert_eq!(answered.status, StatusCode::ACCEPTED, "{}", answered.body);
    upstream.release.add_permits(1);
    let finished = timeout(WAIT, calls.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(finished.status, StatusCode::OK, "{}", finished.body);
    assert!(finished.body.contains(FINISHED), "{}", finished.body);
    let abandoned = traced(&session, &THIRD, message(&THIRD, "tools/call", ECHO_FIELDS));
    let third_app = booted.app.clone();
    calls.spawn(async move { send(&third_app, abandoned).await });
    timeout(WAIT, upstream.entered.notified()).await.unwrap();
    calls.abort_all();
    let Err(cancelled) = timeout(WAIT, calls.join_next()).await.unwrap().unwrap() else {
        panic!("the abandoned call finished instead of being cancelled");
    };
    assert!(cancelled.is_cancelled());
    upstream.release.add_permits(1);
    let listing = message(&FOURTH, "tools/list", "");
    let after = send(&booted.app, traced(&session, &FOURTH, listing)).await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    assert!(after.body.contains("alpha-echo"), "{}", after.body);
    let spans = recorded.get_finished_spans().unwrap();
    for parent in [&FIRST, &SECOND, &FOURTH] {
        assert_rooted(&spans, parent);
    }
    booted.stop(&mut tasks).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sse_session_lifetime() {
    let upstream = Upstream::open(false);
    let mut tasks = JoinSet::new();
    let address = serve_upstream(&upstream, &mut tasks).await;
    let booted = boot(&alpha(address, ""), BTreeMap::new()).await;
    booted.warmed().await;
    let peer: SocketAddr = "127.0.0.1:41361".parse().unwrap();
    let connect = Request::get("/mcp/sse")
        .extension(ConnectInfo(peer))
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let opened = timeout(WAIT, booted.app.clone().oneshot(connect))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.status(), StatusCode::OK);
    let mut events = opened.into_body().into_data_stream();
    let mut seen = String::new();
    read_until(&mut events, &mut seen, "\r\n\r\n").await;
    let target = seen
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap()
        .to_owned();
    assert!(target.contains("?session_id="), "{target}");
    for (body, needle) in [
        (INITIALIZE, r#""id":1"#),
        (INITIALIZED, ""),
        (CALL, FINISHED),
    ] {
        let posted = send(
            &booted.app,
            mcp_post(&target).body(Body::from(body)).unwrap(),
        )
        .await;
        assert_eq!(posted.status, StatusCode::ACCEPTED, "{}", posted.body);
        read_until(&mut events, &mut seen, needle).await;
    }
    assert!(seen.contains(r#""id":3"#), "{seen}");
    assert!(!seen.contains(FAILED), "{seen}");
    drop(events);
    let after = send(
        &booted.app,
        mcp_post(&target).body(Body::from(PING)).unwrap(),
    )
    .await;
    assert_eq!(after.status, StatusCode::NOT_FOUND, "{}", after.body);
    assert_eq!(after.body, "Could not find session");
    booted.stop(&mut tasks).await;
}
