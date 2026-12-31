#![cfg(test)]

mod logging;
mod moderation;
mod toolsets;

use super::responses::{Caller, discover};
use super::{mounted_backend, ports::ProdPorts};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::source_auth::source_identity;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use betterlite_mcp::allowed_union::CacheValue;
use betterlite_mcp::config_loader::ports::InstructionsCache as _;
use betterlite_mcp::openapi_tools::{
    output::OpenApiToolOutput, request_headers::OpenApiCallContext,
};
use betterlite_mcp::registry::{
    public_list::PublicMcpServers as _,
    servers::{RegistrySettings, ServerRegistry},
};
use betterlite_mcp::server_health::instructions::ServerInstructions as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::tool_registry::handler::{ToolHandler, ToolHandlerError};
use betterlite_mcp::toolset_cache::{CachedToolset, ToolsetCache as _};
use betterlite_prompts::arguments::json::Object;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_base::middleware::request_root_paths::RootPaths;
use betterlite_server_mcp::mcp::auth_challenge::ChallengePorts as _;
use betterlite_server_mcp::mcp::gateway_server::OperationsPort as _;
use betterlite_server_mcp::mcp::ops_auth::HeaderInput;
use betterlite_server_mcp::mcp::ops_gateway::backend::{GatewayBackend as _, ListingCall};
use betterlite_server_mcp::mcp::ops_gateway::{
    context::OperationContext, error::GatewayError, operation::GatewayOperation,
};
use betterlite_server_mcp::mcp::session_registry::tracking::Tracking as _;
use betterlite_server_mcp::mcp::transport_handler::TransportPorts as _;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::BoxFuture;
use http::request::Builder;
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        JsonObject, ListToolsResult, PaginatedRequestParams, ProgressNotificationParam,
        ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::slice;
use std::sync::Arc;
use std::time::Duration;
use tokio::{
    net::TcpListener,
    task::{JoinSet, yield_now},
};
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::api::video_content_remix_routes::tests::captured;
use crate::app::mcp::{
    mount, mount_public, start, state::McpState, toolsets::cache::AuthToolsetCache,
};
use crate::app::tests::master_key_config;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::{ReplicaPair, router, state_for, state_over};
use crate::state::ServerState;

const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"tester","version":"1"}}}"#;
const PROMPTS: &str = r#"{"jsonrpc":"2.0","id":2,"method":"prompts/list","params":{}}"#;
const INITIAL_INSTRUCTIONS: &str = "Read upstream";

pub(super) async fn install(state: &ServerState) {
    let server = serde_json::from_str(r#"{"server_id":"inventory","name":"test_srv","server_name":"test_srv","transport":"http","url":"https://test.invalid","instructions":"Only read","available_on_public_internet":true,"allow_all_keys":true,"access_groups":["team"]}"#).unwrap();
    register(state, server).await;
}

async fn register(state: &ServerState, server: MCPServer) {
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *state.shared.mcp_registry.servers.write().await =
        ServerRegistry::new(settings, vec![server], Vec::new());
}

fn mcp_post(path: &str) -> Builder {
    Request::post(path)
        .extension(ConnectInfo("127.0.0.1:8080".parse::<SocketAddr>().unwrap()))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::HOST, "gateway.example")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-mcp-toolset-id", "forged")
}

async fn send(app: &Router, path: &str, body: &'static str) -> Response {
    let request = mcp_post(path).body(Body::from(body)).unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn enabled_outside_key_auth() {
    let app = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let request = Request::get("/mcp/enabled").body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response).await, r#"{"enabled":true}"#);
}

#[rstest]
#[case::bare("/mcp")]
#[case::slash("/mcp/")]
#[case::scoped("/mcp/test_srv")]
#[case::named("/test_srv/mcp")]
#[case::group("/team/mcp")]
#[tokio::test]
async fn initialize_shared_session(#[case] path: &str) {
    let state = state_for(&master_key_config());
    install(&state).await;
    let app = mount_public(Router::new(), &state);
    let response = send(&app, path, INIT).await;
    verify_session(&state, response, None).await;
}

async fn verify_session(state: &Arc<ServerState>, response: Response, expected: Option<&str>) {
    assert_eq!(response.status(), StatusCode::OK);
    let session = response.headers()["mcp-session-id"].to_str().unwrap();
    let transport = &McpState::shared(state).transport;
    let user = transport
        .registry()
        .session_auth(session)
        .unwrap()
        .snapshot();
    assert_eq!(
        source_identity(&user.user_api_key_auth.unwrap()).mcp_toolset_id,
        expected
    );
    assert!(text(response).await.contains("Only read"));
    transport.stop();
}

#[rstest]
#[case::passthrough(
    "none",
    "",
    "http://gateway.example/tenant-a/.well-known/oauth-protected-resource/mcp/test_pass"
)]
#[case::tenant_exchange(
    "oauth2_token_exchange",
    "/gateway",
    "/tenant-a/.well-known/oauth-protected-resource/mcp/test_pass"
)]
#[case::scalar_exchange(
    "oauth2_token_exchange",
    "/tenant-a",
    "/.well-known/oauth-protected-resource/tenant-a/mcp/test_pass"
)]
#[tokio::test]
async fn challenge_uses_request_root(
    #[case] auth_type: &str,
    #[case] scalar_root: &str,
    #[case] expected: &str,
) {
    let mut config = master_key_config();
    let roots = &mut config.sections.request_root_paths;
    roots.server_root_path = scalar_root.to_owned();
    if scalar_root != "/tenant-a" {
        roots.server_root_paths = vec!["/tenant-a".to_owned()];
    }
    let paths = RootPaths::from_settings(roots).unwrap();
    let state = state_for(&config);
    let passthrough = auth_type == "none";
    let server = serde_json::from_str(&format!(r#"{{"server_id":"test_pass","name":"test_pass","server_name":"test_pass","transport":"http","url":"https://test.invalid/mcp","available_on_public_internet":true,"allow_all_keys":true,"auth_type":"{auth_type}","extra_headers":["Authorization"],"oauth_passthrough":{passthrough}}}"#)).unwrap();
    register(&state, server).await;
    let app = paths.wrap(mount_public(Router::new(), &state));
    let request = Request::post("/tenant-a/mcp/test_pass")
        .header("x-litellm-api-key", "sk-master")
        .header(header::HOST, "gateway.example")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(INIT))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let header = response.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .unwrap();
    let metadata = format!(r#"Bearer resource_metadata="{expected}""#);
    if passthrough {
        assert_eq!(header, metadata);
    } else {
        assert!(header.starts_with(&format!(r#"{metadata}, error="invalid_token", "#)));
    }
}

#[tokio::test]
async fn denied_scoped_listing() {
    let state = state_for(&master_key_config());
    let private = serde_json::from_str(r#"{"server_id":"internal","name":"private","transport":"http","url":"https://test.invalid","available_on_public_internet":false,"allow_all_keys":true}"#).unwrap();
    register(&state, private).await;
    let app = mount_public(Router::new(), &state);
    let request = Request::post("/mcp/private")
        .extension(ConnectInfo(
            "203.0.113.1:8080".parse::<SocketAddr>().unwrap(),
        ))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/list","params":{}}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = text(response).await;
    drop(app);
    assert!(payload.contains(r#""code":-32600"#), "{payload}");
    assert!(
        payload.contains("The key is not allowed to access the requested MCP servers: private"),
        "{payload}"
    );
}

#[tokio::test]
async fn proxy_refuses_prompts() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let response = send(&app, "/mcp/proxy", PROMPTS).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await;
    assert!(body.contains("-32601"), "{body}");
    assert!(body.contains("Operation unavailable on /mcp/proxy"));
    let normal = send(&app, "/mcp", PROMPTS).await;
    assert!(text(normal).await.contains("prompts"));
}

#[rstest]
#[case::toolset("/toolset/test-set/mcp", StatusCode::SERVICE_UNAVAILABLE)]
#[case::missing("/unknown/mcp", StatusCode::NOT_FOUND)]
#[case::sse("/mcp/sse/messages", StatusCode::BAD_REQUEST)]
#[case::sse_slash("/mcp/sse/messages/", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn path_errors(#[case] path: &str, #[case] status: StatusCode) {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    assert_eq!(send(&app, path, INIT).await.status(), status);
}

#[tokio::test]
async fn toolset_pins_resolved_id() {
    let pair = ReplicaPair::open().await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    install(&state).await;
    seed_toolset(&state, "curated").await;
    let app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&McpState::shared(&state).backend));
    let allowed = ports.toolset_server_ids("id-12").await.unwrap();
    assert_eq!(allowed.into_iter().collect::<Vec<_>>(), ["inventory"]);
    let response = send(&app, "/toolset/curated/mcp", INIT).await;
    verify_session(&state, response, Some("id-12")).await;
    drop(app);
    drop(state);
    pair.close().await;
}

#[test]
fn yaml_client_policy_loads() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load(concat!(
            "general_settings:\n",
            "  mcp_allowed_clients: [{alias: test-app, value: test-app}]\n",
            "  mcp_client_id_header: x-test-client\n",
        ))
        .unwrap();
    let settings = &config.document.general_settings;
    let Some(ConfigValue::List(allowed)) = settings.get("mcp_allowed_clients") else {
        panic!("missing MCP client list");
    };
    let [ConfigValue::Object(client)] = allowed.as_slice() else {
        panic!("expected one MCP client");
    };
    let name = ConfigValue::Text("test-app".to_owned());
    assert_eq!(client.get("alias"), Some(&name));
    assert_eq!(client.get("value"), Some(&name));
    assert_eq!(
        settings.get("mcp_client_id_header"),
        Some(&ConfigValue::Text("x-test-client".to_owned()))
    );
}

#[tokio::test]
async fn live_allowlist() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    assert_eq!(
        send(&app, "/mcp/proxy", PROMPTS).await.status(),
        StatusCode::OK
    );
    let config = &state.shared.general_settings.state.config;
    let changes = serde_json::from_str(r#"{"mcp_allowed_clients":[{"alias":"app","value":"tool"}],"mcp_client_id_header":"x-client"}"#).unwrap();
    config.lock().await.general_settings.load_yaml(changes);
    let denied = send(&app, "/mcp/proxy", PROMPTS).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let listed = mcp_post("/mcp/proxy")
        .header("x-client", "tool")
        .body(Body::from(PROMPTS))
        .unwrap();
    let admitted = app.clone().oneshot(listed).await.unwrap();
    assert_eq!(admitted.status(), StatusCode::OK);
    assert!(text(admitted).await.contains("-32601"));
    config
        .lock()
        .await
        .general_settings
        .load_yaml(BTreeMap::<String, JsonValue>::new());
    assert_eq!(
        send(&app, "/mcp/proxy", PROMPTS).await.status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn transport_is_shared_across_tasks() {
    let state = state_for(&master_key_config());
    let owner = McpState::shared(&state);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let shared = McpState::shared(&state);
        Arc::clone(&shared.transport)
    });
    let transport = tasks.join_next().await.unwrap().unwrap();
    assert!(Arc::ptr_eq(&owner.transport, &transport));
    assert!(Arc::ptr_eq(
        &owner.transport.registry(),
        &transport.registry()
    ));
}

#[tokio::test]
async fn cleanup_starts_and_stops() {
    let state = state_for(&master_key_config());
    let mcp = McpState::shared(&state);
    let registry = mcp.transport.registry();
    let count = Arc::strong_count(&registry);
    start(&state).await;
    start(&state).await;
    yield_now().await;
    assert_eq!(Arc::strong_count(&registry), count.checked_add(1).unwrap());
    mcp.transport.stop();
    yield_now().await;
    assert_eq!(Arc::strong_count(&registry), count);
}

struct Reader {
    instructions: &'static str,
}

impl ServerHandler for Reader {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .with_instructions(self.instructions)
    }

    async fn call_tool(
        &self,
        _request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let token = context.meta.get_progress_token().unwrap();
        let update = ProgressNotificationParam::new(token, 3.0_f64).with_total(7.0_f64);
        context.peer.notify_progress(update).await.unwrap();
        Ok(CallToolResponse::from(CallToolResult::success(vec![
            ContentBlock::text("done reading"),
        ])))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        let tools = [
            Tool::new("lookup", "Read first", JsonObject::new()),
            Tool::new("alias", "Read duplicate", JsonObject::new()),
            Tool::new("hidden", "Hidden", JsonObject::new()),
        ];
        ready(Ok(ListToolsResult::with_all_items(Vec::from(tools))))
    }
}

const READER_CALL: &str = r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"test_srv-hidden","arguments":{},"_meta":{"progressToken":"host-42"}}}"#;

async fn mount_reader(state: &Arc<ServerState>) -> (Router, JoinSet<()>) {
    let (address, tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    register(state, reader(address)).await;
    let app = mount_public(Router::new(), state);
    state
        .shared
        .mcp_registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert("test_srv-hidden".to_owned(), "test_srv".to_owned());
    (app, tasks)
}

#[tokio::test]
async fn forwards_tool_progress() {
    let state = state_for(&master_key_config());
    let (app, mut tasks) = mount_reader(&state).await;
    let response = send(&app, "/mcp/", READER_CALL).await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = text(response).await;
    let update = payload
        .lines()
        .find(|line| line.contains("notifications/progress"))
        .unwrap();
    assert!(update.contains(r#""progressToken":"host-42""#), "{update}");
    assert!(update.contains(r#""progress":3"#), "{update}");
    assert!(update.contains(r#""total":7"#), "{update}");
    assert!(payload.contains("done reading"), "{payload}");
    tasks.shutdown().await;
}

const DISCOVER: &str = r#"{"model":"chat","input":"Name a prime","stream":true,"tools":[{"type":"mcp","server_label":"Reader","server_url":"https://gateway.example/mcp/test%5Fsrv","allowed_tools":["lookup"]}]}"#;

#[tokio::test]
async fn discovery_uses_explicit_caller() {
    let (address, mut tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let state = state_for(&master_key_config());
    let _app = mount_public(Router::new(), &state);
    register(&state, reader(address)).await;
    let request = serde_json::from_str(DISCOVER).unwrap();
    let mut caller = Caller {
        auth: Arc::new(master_caller().principal.source_key.0.unwrap()),
        address: Some("203.0.113.1".to_owned()),
    };
    logging::assert_denied_listing(&state, &request, &caller).await;
    caller.address = Some("10.0.0.1".to_owned());
    let selected = discover(&state, &request, Some(&caller), Uuid::new_v4)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(selected.call.tools.unwrap().len(), 1);
    tasks.shutdown().await;
}

#[rstest]
#[case::registered("test_srv", "203.0.113.1:8080", None)]
#[case::capitalized("TEST_SRV", "203.0.113.1:8080", None)]
#[case::restricted_network("test_srv", "10.0.0.1:8080", Some("192.0.2.0/24"))]
#[case::literal_group("reader%5Fgroup", "203.0.113.1:8080", None)]
#[tokio::test]
async fn responses_denied_listing(
    #[case] name: &str,
    #[case] peer: &str,
    #[case] network: Option<&str>,
) {
    let refused = RefusedPort::bind().unwrap();
    let (app, state) = responses_app(refused.address, refused.address, "", network).await;
    let (hooks, _callback) = logging::install_loggers(&state);
    let request = mcp_post("/responses")
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
        .body(Body::from(DISCOVER.replace("test%5Fsrv", name)))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = text(response).await;
    assert!(body.contains("permission_error"), "{body}");
    assert!(
        body.contains(&format!(
            "The key is not allowed to access the requested MCP servers: {name}"
        )),
        "{body}"
    );
    let failures = hooks.handed_failures();
    assert_eq!(
        failures
            .iter()
            .filter(|failure| failure.route.as_deref() == Some("/mcp/list_tools"))
            .count(),
        1
    );
}

#[tokio::test]
async fn policy_change_during_grants() {
    use crate::auth_context::testing::caller_through_key_stage;
    use betterlite_server_mcp::mcp::ops_gateway::backend::ScopedCall;
    use futures_util::FutureExt as _;

    let pair = ReplicaPair::open().await;
    let state = state_over(&master_key_config(), Some(pair.stores.clone()));
    let app = mount_public(Router::new(), &state);
    let backend = mounted_backend(&McpState::shared(&state).backend).unwrap();
    let mut server = reader("127.0.0.1:8000".parse().unwrap());
    register(&state, server.clone()).await;
    let caller = caller_through_key_stage(r#"{"user_id":"member"}"#);
    let key = caller.principal.source_key.0.unwrap();
    let mut pending = backend.request_scope(ScopedCall {
        auth: Some(&key),
        names: None,
        client_ip: Some("203.0.113.1"),
    });
    // The uncached submitted-server query suspends after reading allow_all_keys.
    assert!(pending.as_mut().now_or_never().is_none());
    server.fields.available_on_public_internet = true;
    server.fields.allow_all_keys = false;
    register(&state, server).now_or_never().unwrap();
    assert!(pending.await.unwrap().is_empty());
    drop((backend, app, state));
    pair.close().await;
}

#[tokio::test]
async fn published_transport_listing() {
    let (address, mut tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let (app, _state) = responses_app(address, address, "test_srv", None).await;
    let request = mcp_post("/mcp/test_srv")
        .extension(ConnectInfo(SocketAddr::from(([203, 0, 113, 1], 8080))))
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/list","params":{}}"#,
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = text(response).await;
    assert!(payload.contains("test_srv-lookup"), "{payload}");
    tasks.shutdown().await;
}

#[rstest]
#[case::internal("127.0.0.1:8080", "", None)]
#[case::published("203.0.113.1:8080", "test_srv", None)]
#[case::custom_network("203.0.113.1:8080", "", Some("203.0.113.0/24"))]
#[tokio::test]
async fn responses_discovery(
    #[case] peer: &str,
    #[case] published: &str,
    #[case] network: Option<&str>,
) {
    let (address, mut tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let model = serve_model().await;
    let (app, state) = responses_app(address, model.address, published, network).await;
    let logs = logging::record_listings(&state);
    let request = mcp_post("/responses")
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
        .body(Body::from(DISCOVER))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let frames = text(response).await;
    verify_discovery(&frames);
    logs.assert_one_listing(&state, Some("test_srv")).await;
    let sent = captured(model).await.unwrap();
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    verify_unique_tool(&sent.body);
    assert!(sent.body.contains("function"));
    assert!(!sent.body.contains("server_url"));
    tasks.shutdown().await;
}

async fn serve_model() -> Serving {
    let answer = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        MODEL_STREAM,
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || serve(answer, Duration::ZERO));
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

#[rstest]
#[case::exact_server("test_srv", "127.0.0.1:8080", Some("test_srv"))]
#[case::encoded_slash("TEST_SRV", "127.0.0.1:8080", Some("read/TEST_SRV"))]
#[case::toolset("TEST_SRV", "127.0.0.1:8080", None)]
#[case::toolset_only("curated", "127.0.0.1:8080", None)]
#[case::only_toolset_server_public("TEST_SRV", "203.0.113.1:8080", None)]
#[tokio::test]
async fn responses_toolset_precedence(
    #[case] name: &str,
    #[case] peer: &str,
    #[case] filter: Option<&str>,
) {
    let pair = ReplicaPair::open().await;
    let (address, mut tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let model = serve_model().await;
    let config = responses_config(model.address, "inventory");
    let state = state_over(&config, Some(pair.stores.clone()));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    register_readers(&state, address).await;
    seed_toolset(&state, name).await;
    let logs = logging::record_listings(&state);
    let request = mcp_post("/responses")
        .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
        .body(Body::from(toolset_request(filter.unwrap_or(name))))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let frames = text(response).await;
    assert!(
        frames.contains("response.mcp_list_tools.completed"),
        "{frames}"
    );
    verify_selection(&frames, filter);
    let sent = captured(model).await.unwrap();
    verify_selection(&sent.body, filter);
    logs.assert_one_listing(&state, filter).await;
    tasks.shutdown().await;
    drop(state);
    pair.close().await;
}

fn toolset_request(name: &str) -> String {
    DISCOVER
        .replace("test%5Fsrv", &name.replace('/', "%2F"))
        .replace(r#"["lookup"]"#, r#"["lookup","hidden"]"#)
}

fn verify_selection(payload: &str, filter: Option<&str>) {
    assert_eq!(
        payload.contains("inventory-lookup"),
        filter.is_none(),
        "{payload}"
    );
    assert_eq!(
        payload.contains("test_srv-lookup"),
        filter.is_some(),
        "{payload}"
    );
    assert!(!payload.contains("inventory-hidden"), "{payload}");
}

pub(super) async fn register_readers(state: &ServerState, address: SocketAddr) {
    let mut primary = reader(address);
    primary.fields.access_groups = Some(vec!["read/TEST_SRV".to_owned()]);
    let mut inventory = reader(address);
    inventory.fields.server_id = "inventory".to_owned();
    inventory.fields.name = "inventory".to_owned();
    inventory.fields.tool_name_to_display_name = None;
    let mut live = state.shared.mcp_registry.servers.write().await;
    let settings = RegistrySettings {
        public_mcp_servers: live.public_mcp_servers().to_vec(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *live = ServerRegistry::new(settings, vec![primary, inventory], Vec::new());
}

const MODEL_STREAM: &str = concat!(
    "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1741476542,\"model\":\"gpt-4o\",\"status\":\"in_progress\",\"output\":[],\"tools\":[],\"parallel_tool_calls\":true,\"tool_choice\":\"auto\"}}\n\n",
    "data: {\"type\":\"response.output_item.added\",\"sequence_number\":1,\"output_index\":0,\"item\":{\"id\":\"msg_a\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
    "data: {\"type\":\"response.output_text.delta\",\"sequence_number\":2,\"item_id\":\"msg_a\",\"output_index\":0,\"content_index\":0,\"delta\":\"Seven.\"}\n\n",
    "data: {\"type\":\"response.completed\",\"sequence_number\":3,\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1741476542,\"model\":\"gpt-4o\",\"status\":\"completed\",\"output\":[],\"tools\":[],\"parallel_tool_calls\":true,\"tool_choice\":\"auto\"}}\n\n",
    "data: [DONE]\n\n"
);

fn verify_discovery(frames: &str) {
    let added = frames.find("response.output_item.added").unwrap();
    let begin = frames.find("response.mcp_list_tools.in_progress").unwrap();
    let end = frames.find("response.mcp_list_tools.completed").unwrap();
    let listed = frames.find("response.output_item.done").unwrap();
    assert!(
        added < begin && begin < end && end < listed && listed < frames.find("Seven.").unwrap()
    );
    assert!(frames.contains("response.completed"));
    assert!(frames.contains("Reader"));
    assert!(frames.find("response.created").unwrap() < added);
    verify_unique_tool(frames);
}

fn verify_unique_tool(payload: &str) {
    assert_eq!(payload.matches("test_srv-lookup").count(), 1);
    assert!(payload.contains("Read first"));
    assert!(!payload.contains("Read duplicate"));
    assert!(!payload.contains("hidden"));
}

fn responses_config(model: SocketAddr, published: &str) -> Config {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    loader.load(&format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{model}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-master\nlitellm_settings:\n  public_mcp_servers: [{published}]\n"
    )).unwrap()
}

async fn responses_app(
    upstream: SocketAddr,
    model: SocketAddr,
    published: &str,
    network: Option<&str>,
) -> (Router, Arc<ServerState>) {
    let config = responses_config(model, published);
    let state = state_for(&config);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let mut live = state.shared.mcp_registry.servers.write().await;
    let settings = RegistrySettings {
        public_mcp_servers: live.public_mcp_servers().to_vec(),
        public_hub_strict: false,
        internal_ip_ranges: network.map(|range| vec![range.to_owned()]),
    };
    let mut server = reader(upstream);
    server.fields.access_groups = Some(vec!["reader%5Fgroup".to_owned()]);
    *live = ServerRegistry::new(settings, vec![server], Vec::new());
    drop(live);
    (app, state)
}

fn reader(upstream: SocketAddr) -> MCPServer {
    let mut server: MCPServer = serde_json::from_str(r#"{"server_id":"test_srv","name":"test_srv","transport":"http","available_on_public_internet":false,"allow_all_keys":true}"#).unwrap();
    server.fields.url = Some(format!("http://{upstream}/read"));
    server.fields.tool_name_to_display_name = Some(BTreeMap::from([
        ("lookup".to_owned(), "test_srv-lookup".to_owned()),
        ("alias".to_owned(), "test_srv-lookup".to_owned()),
    ]));
    server
}

#[tokio::test]
async fn upstream_instructions_survive_until_reload() {
    let (probe_address, mut probe_tasks) = serve_instructions(INITIAL_INSTRUCTIONS).await;
    let listing_instructions = "Read these instructions from the listing session";
    let (listing_address, mut listing_tasks) = serve_instructions(listing_instructions).await;
    let state = state_for(&master_key_config());
    let mcp = McpState::shared(&state);
    let mut server: MCPServer = serde_json::from_str(
        r#"{"server_id":"inventory","name":"read","server_name":"read","transport":"http","available_on_public_internet":true,"allow_all_keys":true}"#,
    )
    .unwrap();
    server.fields.url = Some(format!("http://{probe_address}/read"));
    register(&state, server.clone()).await;
    let app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&mcp.backend));
    ports.cache_instructions(&server).await.unwrap();
    let primed = ports
        .merge_instructions(slice::from_ref(&server))
        .await
        .unwrap();
    assert_eq!(primed.as_deref(), Some(INITIAL_INSTRUCTIONS));
    mcp.core.registry.instructions.clear();
    assert!(!mcp.core.health.instructions_are_ready(&server));
    server.fields.url = Some(format!("http://{listing_address}/read"));
    register(&state, server.clone()).await;
    list_reader_tools(&mcp).await;
    assert!(mcp.core.health.instructions_are_ready(&server));
    probe_tasks.shutdown().await;
    listing_tasks.shutdown().await;
    let initialized = send(&app, "/mcp/read", INIT).await;
    assert_eq!(initialized.status(), StatusCode::OK);
    assert!(text(initialized).await.contains(listing_instructions));
    assert!(!mcp.core.health.last_probe_within_cooldown("inventory"));
    mcp.core.registry.instructions.clear();
    let cleared = ports
        .merge_instructions(slice::from_ref(&server))
        .await
        .unwrap();
    assert_eq!(cleared, None);
    assert!(!mcp.core.health.instructions_are_ready(&server));
}

async fn list_reader_tools(mcp: &McpState) {
    let backend = mounted_backend(&mcp.backend).unwrap();
    let caller = master_caller();
    let names = ["read".to_owned()];
    let request = ListingCall {
        headers: HeaderInput {
            auth: caller.principal.source_key.0.as_ref(),
            raw: &[],
            per_server: None,
            fallback: None,
            oauth: None,
            scope: None,
        },
        names: Some(&names),
        client_ip: Some("127.0.0.1"),
        proxy_mode: false,
    };
    let listing = backend.list_tools(request, false).await.unwrap();
    assert!(listing.tools.iter().any(|tool| tool.name == "read-lookup"));
}

#[rstest]
#[case::spec(r#"{"server_id":"spec","name":"spec","transport":"http","spec_path":"openapi.json"}"#)]
#[case::configured(
    r#"{"server_id":"text","name":"text","transport":"http","instructions":"Read"}"#
)]
#[case::oauth(r#"{"server_id":"oauth","name":"oauth","transport":"http","auth_type":"oauth2","oauth2_flow":"authorization_code"}"#)]
#[tokio::test]
async fn instruction_probe_skips(#[case] input: &str) {
    let state = state_for(&master_key_config());
    let mcp = McpState::shared(&state);
    let _app = mount_public(Router::new(), &state);
    let ports = ProdPorts::new(&state, Arc::clone(&mcp.backend));
    let server: MCPServer = serde_json::from_str(input).unwrap();
    ports.cache_instructions(&server).await.unwrap();
    assert!(
        !mcp.core
            .health
            .last_probe_within_cooldown(&server.fields.server_id)
    );
}

#[rstest]
#[case::bare("/mcp/sse")]
#[case::slash("/mcp/sse/")]
#[tokio::test]
async fn legacy_sse_endpoints(#[case] path: &str) {
    let state = state_for(&master_key_config());
    install(&state).await;
    let app = mount_public(Router::new(), &state);
    let request = Request::get(path)
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    drop(app);
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
}

#[tokio::test]
async fn duplicate_authorization() {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let request = Request::post("/mcp/")
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::AUTHORIZATION, "Bearer sk-second")
        .body(Body::from(INIT))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    drop(app);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        text(response)
            .await
            .to_lowercase()
            .contains("authorization")
    );
}

#[tokio::test]
async fn shared_backend_lifetime() {
    let state = state_for(&master_key_config());
    let mcp = McpState::shared(&state);
    let ports = ProdPorts::new(&state, Arc::clone(&mcp.backend));
    let keyed = mount(Router::new(), &state);
    let first = ports.tools().unwrap();
    let operations = ports.operations();
    let public = mount_public(Router::new(), &state);
    drop(keyed);
    assert!(Arc::ptr_eq(&first, &ports.tools().unwrap()));
    drop(first);
    let response = send(&public, "/mcp/proxy", PROMPTS).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("-32601"));
    drop(public);
    assert!(matches!(ports.tools(), Err(error) if error.status == 503));
    let _remounted = mount_public(Router::new(), &state);
    ports.tools().unwrap();
    let error = operations
        .execute(
            GatewayOperation::ListTools,
            &OperationContext::default(),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, GatewayError::Other { message, .. } if message == "MCP services unavailable")
    );
}

async fn seed_toolset(state: &ServerState, name: &str) {
    let cache = AuthToolsetCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    let toolset = serde_json::from_value(json!({
        "toolset_name": name, "toolset_id": "id-12",
        "tools": [{"server_id": "inventory", "tool_name": "lookup"}]
    }))
    .unwrap();
    cache
        .set(
            &format!("toolset_name:{name}"),
            &CachedToolset::Found(toolset),
            60.0_f64,
        )
        .await;
    let permissions = CacheValue::Permissions(BTreeMap::from([(
        "inventory".to_owned(),
        vec!["lookup".to_owned()],
    )]));
    cache
        .cache
        .async_set(
            Some("toolset_perms:id-12"),
            &permissions,
            WriteOptions::default(),
        )
        .await
        .unwrap();
}

struct Orphan;

impl ToolHandler for Orphan {
    fn call<'call>(
        &'call self,
        _arguments: &'call Object,
        _context: &'call OpenApiCallContext,
    ) -> BoxFuture<'call, Result<OpenApiToolOutput, ToolHandlerError>> {
        panic!("Orphaned tools cannot be dispatched")
    }
}

#[tokio::test]
async fn orphan_tool_failure() {
    let state = state_for(&master_key_config());
    install(&state).await;
    let app = mount_public(Router::new(), &state);
    state.shared.mcp_registry.tools.register_tool(
        "serialize",
        "Serialize",
        Object::new(),
        Arc::new(Orphan),
    );
    let body = r#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"serialize","arguments":{"obj":{}}}}"#;
    let response = send(&app, "/mcp/", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = text(response).await;
    assert!(
        payload.contains("MCP server for tool 'serialize' is not available"),
        "{payload}"
    );
    assert!(payload.contains(r#""isError":true"#), "{payload}");
}

async fn serve_instructions(instructions: &'static str) -> (SocketAddr, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let service: StreamableHttpService<Reader, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Reader { instructions }),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let upstream = Router::new().nest_service("/read", service);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    (address, tasks)
}
