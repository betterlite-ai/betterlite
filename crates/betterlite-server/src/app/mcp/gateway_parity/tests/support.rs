use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, BodyDataStream, to_bytes};
use axum::extract::{ConnectInfo, State};
use axum::http::request::Builder;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use futures_util::StreamExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::{Notify, Semaphore};
use tokio::task::{JoinSet, yield_now};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app::start;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::{ServerState, logging_wiring};

pub(super) const MASTER_KEY: &str = "sk-gateway-parity-master-key";
pub(super) const PROTOCOL: &str = "2025-06-18";
pub(super) const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test-gateway-client","version":"1.0.0"}}}"#;
pub(super) const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const PATIENCE: Duration = Duration::from_secs(30);

// one request the upstream MCP server received, as the wire carried it
pub(super) struct Seen {
    pub(super) method: String,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

#[derive(Deserialize)]
struct Envelope {
    method: Option<String>,
}

// the upstream peer: it records every request and holds each tools/call until the test releases it
pub(super) struct Upstream {
    pub(super) seen: Mutex<Vec<Seen>>,
    pub(super) entered: Notify,
    pub(super) release: Semaphore,
}

impl Upstream {
    pub(super) fn open(held: bool) -> Arc<Self> {
        let permits = if held { 0 } else { Semaphore::MAX_PERMITS };
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            entered: Notify::new(),
            release: Semaphore::new(permits),
        })
    }

    pub(super) fn bodies(&self, method: &str) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|request| request.method == method)
            .map(|request| request.body.clone())
            .collect()
    }
}

#[derive(Clone)]
struct Catalog(Arc<Upstream>);

impl ServerHandler for Catalog {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        let mut schema = JsonObject::new();
        schema.insert("type".to_owned(), JsonValue::from("object"));
        let echo = Tool::new("echo", "Repeat the text it is given", schema);
        ready(Ok(ListToolsResult::with_all_items(vec![echo])))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.0.entered.notify_one();
        let _permit = self.0.release.acquire().await.unwrap();
        let text = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("text"))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok(CallToolResponse::from(CallToolResult::success(vec![
            ContentBlock::text(text),
        ])))
    }
}

async fn observe(
    State(upstream): State<Arc<Upstream>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    let method = serde_json::from_slice::<Envelope>(&bytes)
        .ok()
        .and_then(|envelope| envelope.method)
        .unwrap_or_default();
    upstream.seen.lock().unwrap().push(Seen {
        method,
        headers: parts.headers.clone(),
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    });
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

// serves the upstream on a loopback port the gateway reaches like any configured MCP server
pub(super) async fn serve_upstream(
    upstream: &Arc<Upstream>,
    tasks: &mut JoinSet<()>,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = Arc::clone(upstream);
    let service: StreamableHttpService<Catalog, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Catalog(Arc::clone(&peer))),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let routes = Router::new()
        .nest_service("/alpha", service)
        .layer(from_fn_with_state(Arc::clone(upstream), observe));
    tasks.spawn(async move {
        axum::serve(listener, routes).await.unwrap();
    });
    address
}

// the operator's mcp_servers entry for alpha, with any extra fields the test names
pub(super) fn alpha(address: SocketAddr, extra: &str) -> String {
    let url = format!("http://{address}/alpha");
    format!(
        r#"{{"alpha":{{"server_id":"test-alpha","transport":"http","auth_type":"none","url":"{url}","available_on_public_internet":true,"allow_all_keys":true{extra}}}}}"#
    )
}

pub(super) struct Booted {
    pub(super) app: Router,
    pub(super) state: Arc<ServerState>,
}

// the production application and its start, over the test's own config, environment and servers
pub(super) async fn boot(servers: &str, lookup: BTreeMap<String, String>) -> Booted {
    let source = format!("general_settings:\n  master_key: {MASTER_KEY}\n");
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(136)).unwrap();
    let values = shared(
        Arc::clone(&chat.model_cost),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    if !servers.is_empty() {
        let configured: JsonValue = serde_json::from_str(servers).unwrap();
        let registry = &values.mcp_registry;
        registry
            .load_servers_from_config(&configured, None)
            .await
            .unwrap();
        timeout(PATIENCE, async {
            while !registry.parts.tasks.is_empty() {
                yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let tasks = TaskTracker::new();
    let (app, state) = application(&config, chat, Arc::new(values), &tasks)
        .await
        .unwrap();
    start(&state).await.unwrap();
    Booted { app, state }
}

impl Booted {
    // the startup discovery fills the tool owners the call path reads
    pub(super) async fn warmed(&self) {
        let registry = &self.state.shared.mcp_registry;
        timeout(PATIENCE, async {
            loop {
                let owner = registry.owners.read().unwrap().mapping.get("echo").cloned();
                if owner.as_deref() == Some("alpha") {
                    break;
                }
                yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    pub(super) async fn stop(self, tasks: &mut JoinSet<()>) {
        let wiring = logging_wiring::Slot::wiring(&self.state).unwrap();
        wiring.pipeline.stop().await;
        tasks.shutdown().await;
    }
}

// an MCP POST from a client on the loopback address, authenticated with the gateway key
pub(super) fn mcp_post(path: &str) -> Builder {
    let peer = "127.0.0.1:41360".parse::<SocketAddr>().unwrap();
    Request::post(path)
        .extension(ConnectInfo(peer))
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .header("mcp-protocol-version", PROTOCOL)
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

pub(super) async fn send(app: &Router, request: Request<Body>) -> Reply {
    let exchange = async {
        let response = app.clone().oneshot(request).await.unwrap();
        let (head, stream) = response.into_parts();
        let bytes = to_bytes(stream, 0x0040_0000).await.unwrap();
        Reply {
            status: head.status,
            headers: head.headers,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    };
    timeout(PATIENCE, exchange).await.unwrap()
}

// initialize and notifications/initialized, so later POSTs ride one stateful session
pub(super) async fn open_session(app: &Router) -> String {
    let opened = send(app, mcp_post("/mcp/").body(Body::from(INITIALIZE)).unwrap()).await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    let session = opened.headers["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let initialized = mcp_post("/mcp/")
        .header("mcp-session-id", &session)
        .body(Body::from(INITIALIZED))
        .unwrap();
    let ready = send(app, initialized).await;
    assert_eq!(ready.status, StatusCode::ACCEPTED, "{}", ready.body);
    session
}

// reads the event stream until its text holds the needle, keeping everything read so far
pub(super) async fn read_until(events: &mut BodyDataStream, seen: &mut String, needle: &str) {
    let reading = async {
        while !seen.contains(needle) {
            let chunk = events.next().await.unwrap().unwrap();
            seen.push_str(&String::from_utf8(chunk.to_vec()).unwrap());
        }
    };
    timeout(PATIENCE, reading).await.unwrap();
}
