use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::request::Builder;
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode, header};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::client::tools::result::{CallToolResult, ToolCallResult};
use betterlite_mcp::request_context::allowlist::McpClientAllowlist;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::toolset_scope::ToolsetScopeError;
use betterlite_mcp::wire_compat::capabilities::versions::SpecVersion;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use secrecy::SecretString;
use tower::ServiceExt as _;

use crate::mcp::auth_challenge::ChallengePorts;
use crate::mcp::auth_challenge::RequestScope;
use crate::mcp::auth_challenge::preemptive::PreemptiveInput;
use crate::mcp::auth_challenge::probe::ProbeAnswer;
use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::debug::auth_diagnostics::request_context;
use crate::mcp::gateway_server::OperationsPort;
use crate::mcp::ops_auth::prepare_headers;
use crate::mcp::ops_gateway::backend::{RequestCredentials, context_headers};
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::{GatewayOperation, ProgressSink};
use crate::mcp::ops_gateway::results::{GatewayResult, ListToolsResult};
use crate::mcp::request_admission::Admitted;
use crate::mcp::session_auth::SessionAuth;
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::routing::owner_fingerprint;
use crate::mcp::transport_handler::AdmitRequest;
use crate::mcp::transport_handler::McpTransport;
use crate::mcp::transport_handler::TransportPorts;
use crate::mcp::transport_handler::errors::Failure;
use crate::mcp::transport_handler::routes::mcp_app_routes;
use crate::mcp::transport_handler::shared::RequestFacts;

pub(crate) const TEST_IP: &str = "203.0.113.9";
pub(crate) const DEFAULT_API_KEY: &str = "sk-test-key";
pub(crate) const API_KEY_HEADER: &str = "x-test-api-key";
const SERVERS_HEADER: &str = "x-mcp-servers";
pub(crate) const BASE_URL: &str = "https://proxy.test";
pub(crate) const INITIALIZE_BODY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","#,
    r#""capabilities":{},"clientInfo":{"name":"test-client","version":"1.0"}}}"#
);
pub(crate) const MODERN_TOOLS_LIST_BODY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":7,"method":"tools/list","params":{"_meta":{"#,
    r#""io.modelcontextprotocol/protocolVersion":"2026-07-28","#,
    r#""io.modelcontextprotocol/clientCapabilities":{}}}}"#
);
pub(crate) const TOOLS_LIST_BODY: &str =
    r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
pub(crate) const TOOLS_CALL_BODY: &str = concat!(
    r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","#,
    r#""params":{"name":"team-one/echo","arguments":{}}}"#
);
pub(crate) const JSONRPC_RESPONSE_BODY: &str = r#"{"jsonrpc":"2.0","id":9,"result":{"tools":[]}}"#;

#[derive(Clone, Debug, Default)]
pub(crate) enum AdmitMode {
    #[default]
    Admitted,
    Http,
    Upstream,
    Proxy,
    Other,
}

impl AdmitMode {
    fn failure(&self) -> Option<Failure> {
        match self {
            Self::Admitted => None,
            Self::Http => Some(Failure::Http(McpHttpError {
                status: 401,
                detail: JsonValue::String("Unauthorized".to_owned()),
                headers: vec![("www-authenticate".to_owned(), "Bearer test".to_owned())],
            })),
            Self::Upstream => Some(Failure::UpstreamAuth(UpstreamAuthError {
                status_code: 401,
                www_authenticate: None,
                server_name: "test-server".to_owned(),
            })),
            Self::Proxy => Some(Failure::Proxy {
                code: Some("429".to_owned()),
                message: "rate limited".to_owned(),
                headers: vec![("retry-after".to_owned(), "7".to_owned())],
            }),
            Self::Other => Some(Failure::Other("test admission failure".to_owned())),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeOperations {
    pub(crate) calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl OperationsPort for FakeOperations {
    async fn execute(
        &self,
        operation: GatewayOperation,
        context: &OperationContext,
        _host_progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<GatewayResult, GatewayError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("execute".to_owned());
        answer(operation, context)
    }
}

fn answer(
    operation: GatewayOperation,
    context: &OperationContext,
) -> Result<GatewayResult, GatewayError> {
    match operation {
        GatewayOperation::ListTools => Ok(GatewayResult::ListTools(list_tools())),
        GatewayOperation::CallTool(_params) => tool_call_answer(context),
        GatewayOperation::Discover
        | GatewayOperation::Authorized(_)
        | GatewayOperation::ListPrompts
        | GatewayOperation::GetPrompt(_)
        | GatewayOperation::ListResources
        | GatewayOperation::ListResourceTemplates
        | GatewayOperation::ReadResource(_) => Err(GatewayError::Other {
            error_type: "test-unexpected-operation".to_owned(),
            message: "the test expected no operation here".to_owned(),
        }),
    }
}

fn list_tools() -> ListToolsResult {
    serde_json::from_str(r#"{"tools":[]}"#).expect("the tools fixture parses")
}

// A tools/call whose per-server auth is prepared through the request's own diagnostics handle
fn tool_call_answer(context: &OperationContext) -> Result<GatewayResult, GatewayError> {
    let name = context
        .mcp_servers
        .as_deref()
        .and_then(<[String]>::first)
        .ok_or_else(|| GatewayError::Other {
            error_type: "test-no-server".to_owned(),
            message: "the test expected a scoped server".to_owned(),
        })?;
    let credentials = RequestCredentials::from_context(context);
    prepare_headers(
        &server(name),
        &context_headers(context),
        &mut request_context(credentials.diagnostics),
    )
    .map_err(|error| GatewayError::Other {
        error_type: "AuthError".to_owned(),
        message: error.to_string(),
    })?;
    Ok(GatewayResult::ToolCall(ToolCallResult::Complete(
        CallToolResult {
            content: Vec::new(),
            is_error: false,
            structured_content: None,
            meta: None,
        },
    )))
}

pub(crate) struct TestPorts {
    pub(crate) events: Arc<Mutex<Vec<String>>>,
    pub(crate) servers: Vec<MCPServer>,
    pub(crate) allowed: Vec<MCPServer>,
    pub(crate) versions: Vec<SpecVersion>,
    pub(crate) cors: Vec<String>,
    pub(crate) allowlist: Option<McpClientAllowlist>,
    pub(crate) admit_mode: AdmitMode,
    pub(crate) toolset_ids: BTreeSet<String>,
    pub(crate) toolset_forbidden: bool,
    pub(crate) fail_allowed: Arc<AtomicBool>,
    pub(crate) instructions: Option<String>,
    pub(crate) operations: FakeOperations,
}

impl TestPorts {
    pub(crate) fn new() -> Self {
        Self {
            events: Arc::default(),
            servers: Vec::new(),
            allowed: Vec::new(),
            versions: SpecVersion::ALL.to_vec(),
            cors: Vec::new(),
            allowlist: None,
            admit_mode: AdmitMode::default(),
            toolset_ids: BTreeSet::new(),
            toolset_forbidden: false,
            fail_allowed: Arc::new(AtomicBool::new(false)),
            instructions: None,
            operations: FakeOperations::default(),
        }
    }

    fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    fn scope_event(&self, label: &str, scope: &RequestScope<'_>) {
        let names = scope.mcp_servers.unwrap_or_default().join(",");
        self.record(format!("{label}:{names}"));
    }
}

impl ChallengePorts for TestPorts {
    fn server_by_name(
        &self,
        name: &str,
        _client_ip: Option<&str>,
    ) -> impl Future<Output = Result<Option<MCPServer>, McpHttpError>> + Send {
        self.record(format!("server_by_name:{name}"));
        ready(Ok(self
            .servers
            .iter()
            .find(|server| server.fields.name == name)
            .cloned()))
    }

    fn ensure_discovered(
        &self,
        server: MCPServer,
    ) -> impl Future<Output = Result<MCPServer, McpHttpError>> + Send {
        self.record("ensure_discovered".to_owned());
        ready(Ok(server))
    }

    fn has_user_oauth_token(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, McpHttpError>> + Send {
        self.record("has_user_oauth_token".to_owned());
        ready(Ok(false))
    }

    fn preflight_token_exchange(
        &self,
        server: &MCPServer,
        input: &PreemptiveInput<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        self.record(format!(
            "preflight:{}:{}",
            server.fields.server_id, input.view.route_path
        ));
        ready(Ok(()))
    }

    fn token_exchange_challenge(
        &self,
        _server: &MCPServer,
        _root_path: &str,
    ) -> impl Future<Output = McpHttpError> + Send {
        self.record("token_exchange_challenge".to_owned());
        ready(McpHttpError {
            status: 401,
            detail: JsonValue::String("Unauthorized".to_owned()),
            headers: Vec::new(),
        })
    }

    fn allowed_servers(
        &self,
        scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, McpHttpError>> + Send {
        self.scope_event("allowed_servers", scope);
        let servers = self.allowed.clone();
        if self.fail_allowed.load(Ordering::Relaxed) {
            return ready(Err(allowed_servers_unavailable()));
        }
        ready(Ok(servers))
    }

    fn refuse_empty_initialize(
        &self,
        _allowed: &[MCPServer],
        _scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        self.record("refuse_empty_initialize".to_owned());
        ready(Ok(()))
    }

    fn cache_instructions(
        &self,
        _server: &MCPServer,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        self.record("cache_instructions".to_owned());
        ready(Ok(()))
    }

    fn merge_instructions(
        &self,
        _allowed: &[MCPServer],
    ) -> impl Future<Output = Result<Option<String>, McpHttpError>> + Send {
        self.record("merge_instructions".to_owned());
        ready(Ok(self.instructions.clone()))
    }

    fn probe(
        &self,
        _url: &str,
        _authorization: &SecretString,
        _timeout: Duration,
    ) -> impl Future<Output = ProbeAnswer> + Send {
        self.record("probe".to_owned());
        ready(ProbeAnswer {
            status: 200,
            www_authenticate: None,
        })
    }
}

// the failure answer allowed_servers hands back when the double is told to fail
fn allowed_servers_unavailable() -> McpHttpError {
    McpHttpError {
        status: 503,
        detail: JsonValue::String("allowed servers failed".to_owned()),
        headers: Vec::new(),
    }
}

impl TransportPorts for TestPorts {
    type Operations = FakeOperations;

    fn admit(
        &self,
        request: AdmitRequest<'_>,
    ) -> impl Future<Output = Result<Admitted, Failure>> + Send {
        self.record("admit".to_owned());
        if let Some(failure) = self.admit_mode.failure() {
            return ready(Err(failure));
        }
        let api_key = header_text(&request, API_KEY_HEADER).unwrap_or(DEFAULT_API_KEY);
        let servers = header_text(&request, SERVERS_HEADER).map(server_names);
        let oauth2_headers = header_text(&request, "x-test-oauth2")
            .map(|value| BTreeMap::from([("authorization".to_owned(), value.to_owned())]))
            .unwrap_or_default();
        let mcp_server_auth_headers = header_text(&request, "x-test-server-auth")
            .map(|value| {
                BTreeMap::from([(
                    "team-one".to_owned(),
                    BTreeMap::from([("authorization".to_owned(), value.to_owned())]),
                )])
            })
            .unwrap_or_default();
        ready(Ok(Admitted {
            auth: auth(api_key),
            mcp_auth_header: None,
            mcp_servers: servers,
            mcp_server_auth_headers,
            oauth2_headers,
            raw_headers: raw_headers(&request.parts.headers),
        }))
    }

    fn client_ip(&self, _parts: &Parts) -> Option<String> {
        Some(TEST_IP.to_owned())
    }

    fn request_facts(&self, parts: &Parts) -> RequestFacts {
        RequestFacts {
            base_url: BASE_URL.to_owned(),
            route_path: parts.uri.path().to_owned(),
            root_path: String::new(),
            effective_root_path: String::new(),
        }
    }

    fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        toolset_id: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, ToolsetScopeError>> + Send {
        self.record(format!("apply_toolset_scope:{toolset_id}"));
        if self.toolset_forbidden {
            return ready(Err(ToolsetScopeError::Forbidden(
                "the toolset is not permitted".to_owned(),
            )));
        }
        ready(Ok(auth.clone()))
    }

    fn toolset_server_ids(
        &self,
        toolset_id: &str,
    ) -> impl Future<Output = Result<BTreeSet<String>, ToolsetScopeError>> + Send {
        self.record(format!("toolset_server_ids:{toolset_id}"));
        ready(Ok(self.toolset_ids.clone()))
    }

    fn client_allowlist(&self) -> Option<McpClientAllowlist> {
        self.allowlist.clone()
    }

    fn cors_origins(&self) -> Vec<String> {
        self.cors.clone()
    }

    fn configured_versions(&self) -> Vec<SpecVersion> {
        self.versions.clone()
    }

    fn operations(&self) -> Self::Operations {
        self.operations.clone()
    }
}

fn header_text<'route>(request: &AdmitRequest<'route>, name: &str) -> Option<&'route str> {
    let value = request.parts.headers.get(name)?;
    value.to_str().ok()
}

fn server_names(value: &str) -> Vec<String> {
    value
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn raw_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect()
}

pub(crate) fn auth(api_key: &str) -> UserAPIKeyAuth {
    let encoded = format!(r#"{{"api_key":"{api_key}","user_id":"test-user"}}"#);
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(&encoded).expect("the auth fixture parses");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the auth fixture builds")
}

pub(crate) fn owner(api_key: &str) -> String {
    let oauth2 = BTreeMap::new();
    owner_fingerprint(Some(&auth(api_key)), Some(&oauth2), Some(TEST_IP))
}

pub(crate) fn session_auth(api_key: &str) -> SessionAuth {
    let base = admitted(api_key);
    SessionAuth::new(McpAuthFields {
        user_api_key_auth: Some(base.auth),
        mcp_auth_header: None,
        mcp_servers: base.mcp_servers,
        mcp_server_auth_headers: None,
        oauth2_headers: None,
        mcp_protocol_version: None,
        raw_headers: None,
        client_ip: None,
    })
}

pub(crate) fn admitted(api_key: &str) -> Admitted {
    Admitted {
        auth: auth(api_key),
        mcp_auth_header: None,
        mcp_servers: None,
        mcp_server_auth_headers: BTreeMap::new(),
        oauth2_headers: BTreeMap::new(),
        raw_headers: Vec::new(),
    }
}

pub(crate) fn server(name: &str) -> MCPServer {
    let encoded = format!(
        r#"{{"server_id":"{name}","name":"{name}","alias":"{name}","transport":"http","url":"https://{name}.test/mcp"}}"#
    );
    serde_json::from_str(&encoded).expect("the server fixture parses")
}

pub(crate) fn passthrough_server(name: &str) -> MCPServer {
    let encoded = format!(
        r#"{{"server_id":"{name}","name":"{name}","alias":"{name}","transport":"http","url":"https://{name}.test/mcp","oauth_passthrough":true,"extra_headers":["authorization"]}}"#
    );
    serde_json::from_str(&encoded).expect("the passthrough server fixture parses")
}

pub(crate) fn allowlist(aliases: &[(&str, &str)], header_name: &str) -> McpClientAllowlist {
    let aliases_by_value = aliases
        .iter()
        .map(|(value, alias)| ((*value).to_owned(), (*alias).to_owned()))
        .collect();
    McpClientAllowlist {
        aliases_by_value,
        jwt_field: None,
        header: Some(header_name.to_owned()),
    }
}

pub(crate) fn transport(ports: TestPorts) -> Arc<McpTransport<TestPorts>> {
    Arc::new(McpTransport::new(ports))
}

pub(crate) fn router(transport: &Arc<McpTransport<TestPorts>>) -> Router {
    mcp_app_routes(Arc::clone(transport))
}

pub(crate) fn post(uri: &str, body: &str) -> Request<Body> {
    post_with(uri, body, None, DEFAULT_API_KEY)
}

fn request_builder(method: Method, uri: &str, api_key: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(API_KEY_HEADER, api_key)
}

pub(crate) fn post_with(
    uri: &str,
    body: &str,
    session: Option<&str>,
    api_key: &str,
) -> Request<Body> {
    let mut builder = request_builder(Method::POST, uri, api_key)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(id) = session {
        builder = builder.header("mcp-session-id", id);
    }
    builder
        .body(Body::from(body.to_owned()))
        .expect("a request")
}

pub(crate) fn get(uri: &str, api_key: &str) -> Request<Body> {
    request_builder(Method::GET, uri, api_key)
        .header(header::ACCEPT, "text/event-stream")
        .body(Body::empty())
        .expect("a request")
}

pub(crate) fn delete(uri: &str, session: &str, api_key: &str) -> Request<Body> {
    request_builder(Method::DELETE, uri, api_key)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-session-id", session)
        .body(Body::empty())
        .expect("a request")
}

pub(crate) async fn send(router: &Router, request: Request<Body>) -> Response<Body> {
    router.clone().oneshot(request).await.expect("a response")
}

pub(crate) async fn body_text(response: Response<Body>) -> String {
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a utf-8 body")
}

pub(crate) fn header(response: &Response<Body>, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(crate) async fn initialize(router: &Router, api_key: &str) -> String {
    let response = send(router, post_with("/mcp/", INITIALIZE_BODY, None, api_key)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let id = header(&response, "mcp-session-id").expect("the session id header");
    let _body = body_text(response).await;
    id
}

pub(crate) fn events(events: &Arc<Mutex<Vec<String>>>) -> Vec<String> {
    events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(crate) fn position(events: &[String], needle: &str) -> usize {
    events
        .iter()
        .position(|event| event == needle)
        .unwrap_or_else(|| panic!("the event {needle} was recorded: {events:?}"))
}

pub(crate) fn data_payload(event: &str) -> String {
    event
        .split_once("data: ")
        .map(|(_prefix, rest)| rest.trim_end().to_owned())
        .expect("an SSE data line")
}
