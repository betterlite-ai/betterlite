#![cfg(test)]

use std::{
    collections::BTreeMap,
    future::{Future, ready},
    io::{Error, ErrorKind},
    mem::take,
    ptr::addr_eq,
    slice,
    sync::Arc,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::Method,
    middleware::{Next, from_fn},
    response::Response,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::{
    credentials::AuthValue,
    faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault},
    rest_access::headers::ServerAuthHeader,
    server_record::MCPServer,
};
use betterlite_server_mcp::mcp::{
    catalog_guard::{
        CatalogAlert,
        types::{MCPServer as GuardServer, MCPTool},
    },
    ops_gateway::backend::{GatewayBackend as _, ListingCall, context_headers},
    ops_listing::backend::DiscoveryKind,
    tool_listing::{
        catalog::CatalogLogging,
        error::{Failure, ListingError},
    },
};
use futures_util::future::BoxFuture;
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        ErrorData, JsonObject, ListPromptsResult, ListToolsResult, PaginatedRequestParams,
        ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::{net::TcpListener, task::JoinSet};

use super::{
    super::{
        Ports, startup,
        tests::{operation, ports_for, registry_with, tool_server},
    },
    ServerListing,
};
use crate::{
    api::mcp_rest_tools::{
        error::ToolFetchError,
        ports::{FaultTag, ServerToolsRequest, ToolListPorts as _},
    },
    app::mcp::state::McpState,
    routes::tests::{empty_config, state_for},
};

struct Logging;

impl CatalogLogging for Logging {
    fn scan<'call>(
        &'call self,
        _server: &'call GuardServer,
        tools: Vec<MCPTool>,
        _drift: Option<CatalogAlert>,
    ) -> BoxFuture<'call, Vec<MCPTool>> {
        Box::pin(async move { tools })
    }
}

#[rstest]
#[case::with_guardrails(true)]
#[case::catalog(false)]
fn listing_keeps_the_caller(#[case] guardrails: bool) {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String("mcp-owner".to_owned()),
    )])))
    .unwrap();
    let server = tool_server();
    let raw = BTreeMap::from([("test-header".to_owned(), "kept".to_owned())]);
    let listing = ServerListing::from(ServerToolsRequest {
        root: None,
        server: &server,
        server_auth_header: Some(ServerAuthHeader::Shared(SecretString::from("shared"))),
        extra_headers: Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer forwarded".to_owned(),
        )])),
        raw_headers: &raw,
        client_ip: Some("192.0.2.1"),
        user_auth: Some(&caller),
        guardrails,
    });
    let request = listing.request(&Logging, "/gateway");
    assert_eq!(request.caller.root_path, "/gateway");
    assert!(addr_eq(request.caller.auth.unwrap(), &raw const caller));
    assert_eq!(request.caller.client_ip, Some("192.0.2.1"));
    let first = request.caller.raw_headers.first().unwrap();
    assert_eq!(first.1.expose_secret(), "kept");
    assert_eq!(
        request.extra_headers["Authorization"].expose_secret(),
        "Bearer forwarded"
    );
    assert!(
        matches!(request.mcp_auth_header,Some(AuthValue::Text(value)) if value.expose_secret()=="shared")
    );
    assert_eq!(request.logging.is_some(), guardrails);
    assert!(!request.add_prefix);
}

#[test]
fn per_server_headers_stay_named() {
    let raw = BTreeMap::new();
    let server = tool_server();
    let listing = ServerListing::from(ServerToolsRequest {
        root: None,
        server: &server,
        server_auth_header: Some(ServerAuthHeader::PerServer(BTreeMap::from([(
            "X-Key".to_owned(),
            SecretString::from("per-server"),
        )]))),
        extra_headers: None,
        raw_headers: &raw,
        client_ip: None,
        user_auth: None,
        guardrails: false,
    });
    let request = listing.request(&Logging, "/gateway");
    assert_eq!(request.caller.root_path, "/gateway");
    assert!(request.caller.auth.is_none());
    assert!(request.extra_headers.is_empty());
    assert!(
        matches!(request.mcp_auth_header,Some(AuthValue::Headers(map)) if map.get("X-Key").unwrap().expose_secret()=="per-server")
    );
}

#[rstest]
#[case::auth(ListFaultCategory::AuthRequired, FaultTag::AuthRequired)]
#[case::forbidden(ListFaultCategory::Forbidden, FaultTag::Forbidden)]
#[case::timeout(ListFaultCategory::Timeout, FaultTag::Timeout)]
#[case::unreachable(ListFaultCategory::Unreachable, FaultTag::Unreachable)]
#[case::upstream(ListFaultCategory::UpstreamError, FaultTag::UpstreamError)]
#[case::internal(ListFaultCategory::Internal, FaultTag::Internal)]
fn retains_listing_fault(#[case] tag: ListFaultCategory, #[case] expected: FaultTag) {
    let failure = ListingError::Failed {
        carrier: ListCarrier::ServerList {
            fault: ServerListFault {
                tag,
                status_code: Some(503),
            },
            server_name: "toolsrv".to_owned(),
        },
        source: Box::new(Failure::Connection(Error::from(
            ErrorKind::ConnectionRefused,
        ))),
    };
    assert!(
        matches!(ToolFetchError::from(failure),ToolFetchError::Listed(error) if error.fault.tag==expected && error.fault.status_code==Some(503) && error.server_name=="toolsrv")
    );
}

#[test]
fn retains_upstream_challenge() {
    let failure = ListingError::Failed {
        carrier: ListCarrier::UpstreamAuth {
            status_code: 401,
            www_authenticate: Some("Bearer".to_owned()),
            server_name: "toolsrv".to_owned(),
        },
        source: Box::new(Failure::Connection(Error::from(
            ErrorKind::ConnectionRefused,
        ))),
    };
    assert!(
        matches!(ToolFetchError::from(failure),ToolFetchError::UpstreamAuth(error) if error.status_code==401 && error.www_authenticate.as_deref()==Some("Bearer") && error.server_name=="toolsrv")
    );
}

#[derive(Deserialize)]
struct Packet {
    method: String,
    id: Option<i64>,
}

async fn check_session_ids(mut request: Request, next: Next) -> Response {
    if request.method() == Method::POST {
        let bytes = to_bytes(take(request.body_mut()), 8192).await.unwrap();
        let packet: Packet = serde_json::from_slice(&bytes).unwrap();
        match packet.method.as_str() {
            "initialize" => assert_eq!(packet.id, Some(1)),
            "tools/list" => {
                assert_eq!(packet.id, Some(2));
                if request.headers().contains_key("x-test-byok") {
                    assert_eq!(request.headers()["authorization"], "Bearer supplied");
                }
            }
            "prompts/list" => assert!(packet.id.is_some()),
            "tools/call" => {
                assert!(packet.id.is_some());
                assert_eq!(request.headers()["authorization"], "Bearer user-token");
            }
            _ => assert!(packet.id.is_none()),
        }
        *request.body_mut() = Body::from(bytes);
    }
    next.run(request).await
}

struct Catalog(ListPromptsResult);

impl ServerHandler for Catalog {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        assert_eq!(request.name, "serialize");
        let content = ContentBlock::text("serialized by toolsrv");
        Ok(CallToolResponse::Complete(CallToolResult::success(vec![
            content,
        ])))
    }
    fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListPromptsResult, ErrorData>> {
        ready(Ok(self.0.clone()))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "serialize",
            "Return JSON",
            JsonObject::new(),
        )])))
    }
}

async fn catalog_server() -> (MCPServer, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let prompt_list: ListPromptsResult =
        serde_json::from_str(r#"{"prompts":[{"name":"explain","description":"Explain"}]}"#)
            .unwrap();
    let service: StreamableHttpService<Catalog, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Catalog(prompt_list.clone())),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let app = Router::new()
        .nest_service("/mcp", service)
        .layer(from_fn(check_session_ids));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut server = tool_server();
    server.fields.url = Some(format!("http://{address}/mcp"));
    (server, tasks)
}

#[tokio::test]
async fn rest_keeps_unprefixed_names() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let (server, mut tasks) = catalog_server().await;
    let raw = BTreeMap::new();
    let input = ServerListing::from(ServerToolsRequest {
        root: None,
        server: &server,
        server_auth_header: None,
        extra_headers: None,
        raw_headers: &raw,
        client_ip: None,
        user_auth: None,
        guardrails: true,
    });
    let listing = &mcp.upstream.as_ref().unwrap().listing;
    let tools = Box::pin(input.list_server_tools(listing, &Logging))
        .await
        .unwrap();
    check_startup_listing(&mcp, &server).await;
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    Box::pin(check_authorized_catalog(&ports, &server)).await;
    tasks.shutdown().await;
    assert_eq!(tools.len(), 1);
    let tool = tools.first().unwrap();
    assert_eq!(tool.name, "serialize");
    assert_eq!(tool.description.as_deref(), Some("Return JSON"));
}

async fn check_startup_listing(mcp: &McpState, server: &MCPServer) {
    let listing = &mcp.upstream.as_ref().unwrap().listing;
    let registry = &mcp.core.registry;
    *registry.servers.write().await = registry_with(server.clone(), Vec::new());
    startup::install(registry, listing);
    assert!(registry.lister.lister.initialized());
    let names = timeout(Duration::from_secs(10), startup_owners(registry))
        .await
        .unwrap();
    assert_eq!(&names["serialize"], "toolsrv");
    assert_eq!(&names["toolsrv-serialize"], "toolsrv");
}

async fn check_authorized_catalog(ports: &Ports, server: &MCPServer) {
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"]}}"#).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap();
    let rest = ServerToolsRequest {
        root: None,
        server,
        server_auth_header: None,
        extra_headers: None,
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        user_auth: Some(&caller),
        guardrails: false,
    };
    let catalog = Box::pin(ports.list_server_tools(rest)).await.unwrap();
    assert_eq!(catalog.first().unwrap().name, "serialize");
    let context = operation(caller);
    let request = || ListingCall {
        headers: context_headers(&context),
        names: None,
        client_ip: None,
        proxy_mode: false,
    };
    let prompts = ports.discover(DiscoveryKind::Prompts, request()).await;
    assert_eq!(prompts.prompts.len(), 1);
    let aggregate = ports.list_tools(request(), false).await.unwrap();
    assert_eq!(aggregate.tools.len(), 1);
    check_virtual_listing(ports, context).await;
}

use std::{future::pending, time::Duration};

use betterlite_mcp::client::{
    sdk_runtime::{handler::ServerRequestHandlers, session::SdkSessionContext},
    sdk_transport::error::SdkError,
    sessions::{
        negotiate::Callbacks,
        runtime::{SessionContext as _, SessionOptions},
        stream::MessageHandler,
    },
};
use rmcp::{
    RoleClient,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};
use tokio::sync::oneshot;

struct SessionTransport(Option<oneshot::Sender<()>>);

impl Transport<RoleClient> for SessionTransport {
    type Error = SdkError;
    fn send(
        &mut self,
        _message: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), SdkError>> + Send + 'static {
        ready(Ok(()))
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        pending().await
    }

    fn close(&mut self) -> impl Future<Output = Result<(), SdkError>> + Send {
        self.0.take().unwrap().send(()).unwrap();
        ready(Ok(()))
    }
}

#[tokio::test]
async fn session_closes_transport() {
    let (closed, mut observed) = oneshot::channel();
    let settings = SessionOptions {
        handlers: ServerRequestHandlers::default(),
        callbacks: Callbacks::default(),
        read_timeout: Duration::from_secs(1),
        message_handler: MessageHandler::default(),
    };
    let mut session = SdkSessionContext::new(
        SessionTransport(Some(closed)),
        settings,
        MessageHandler::default(),
        None,
    );
    let _peer = session.enter().await.unwrap();
    session.exit().await.unwrap();
    observed.try_recv().unwrap();
}

use betterlite_server_mcp::mcp::{
    ops_execution::types::RequestData,
    ops_gateway::context::OperationContext,
    search_handlers::{
        ports::McpOperations as _,
        types::{CallerScope, McpRequestScope},
    },
};
use tokio::sync::OnceCell;

use super::super::virtual_tools::Gateway;

async fn check_virtual_listing(ports: &Ports, context: OperationContext) {
    let gateway = Gateway {
        root: "/tenant",
        log: None,
        backend: ports,
        context,
        servers: OnceCell::new(),
        data: RequestData::new(),
    };
    let listed = gateway
        .list_mcp_tools(&CallerScope::default(), &McpRequestScope::default(), false)
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed.first().unwrap().name.ends_with("serialize"));
}

use betterlite_server_ops::server_registries::mcp::McpRegistry;
use tokio::{task::yield_now, time::timeout};

async fn startup_owners(registry: &McpRegistry) -> BTreeMap<String, String> {
    loop {
        let names = registry.owners.read().unwrap().mapping.clone();
        if names.contains_key("serialize") {
            return names;
        }
        yield_now().await;
    }
}

use betterlite_mcp::registry_reload::ports::ToolListError;

#[test]
fn startup_preserves_causes() {
    let source = || {
        Box::new(Failure::Connection(Error::from(
            ErrorKind::ConnectionRefused,
        )))
    };
    let carrier = ListCarrier::ServerList {
        fault: ServerListFault {
            tag: ListFaultCategory::Unreachable,
            status_code: None,
        },
        server_name: "toolsrv".to_owned(),
    };
    let failed = startup::failure(ListingError::Failed {
        carrier,
        source: source(),
    });
    let ToolListError::Listing(ListingError::Failed { source: cause, .. }) = failed else {
        panic!("missing cause")
    };
    assert!(
        matches!(*cause,Failure::Connection(error) if error.kind()==ErrorKind::ConnectionRefused)
    );
    let challenge = ListCarrier::UpstreamAuth {
        status_code: 401,
        www_authenticate: Some("Bearer".to_owned()),
        server_name: "toolsrv".to_owned(),
    };
    let denied = startup::failure(ListingError::Failed {
        carrier: challenge,
        source: source(),
    });
    assert!(
        matches!(denied, ToolListError::UpstreamAuth(error) if error.status_code==401 && error.www_authenticate.as_deref()==Some("Bearer") && error.server_name=="toolsrv")
    );
}

use super::super::direct::Details;
use crate::api::mcp_rest_tool_execution::ports::{
    CallLog, ExecuteToolCall, ToolCallMetadata, ToolCallPorts as _, VirtualToolCallRequest,
};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::{
    client::tools::result::{
        CallToolResult as ToolReply, ContentBlock as ReplyBlock, ToolCallResult,
    },
    rest_access::headers::McpRequestHeaders,
};
use betterlite_server_mcp::mcp::{
    hook_payloads::GuardrailContext, ops_execution::logging::ToolCallLog,
};
use betterlite_server_ops::server_registries::mcp::ports::{BoxedToolLister, ListedTools};
use chrono::Utc;
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock};
use tokio::sync::Notify;

struct Pending(Notify, Notify);
impl BoxedToolLister for Pending {
    fn list_tools<'call>(&'call self, server: &'call MCPServer) -> ListedTools<'call> {
        Box::pin(async move {
            assert_eq!(server.fields.server_id, "slow");
            self.0.notify_one();
            self.1.notified().await;
            Ok(Vec::new())
        })
    }
}
struct TestLog(Details<'static>);
impl CallLog for TestLog {
    fn logging(&self) -> &dyn ToolCallLog {
        &self.0
    }
    fn stamp_tool_metadata(&self, _metadata: &ToolCallMetadata) {}
}

use super::super::tests::ports as live_ports;

async fn oauth_catalog() -> (MCPServer, JoinSet<()>) {
    let (mut server, tasks) = catalog_server().await;
    server.fields.auth_type = Some(MCPAuth::Oauth2);
    server.fields.delegate_auth_to_upstream = true;
    server.fields.mcp_info = Some(
        serde_json::from_str(
            r#"{"server_name":"toolsrv","mcp_server_cost_info":{"input_cost_per_token":0.5}}"#,
        )
        .unwrap(),
    );
    (server, tasks)
}

use super::super::tests::authorized_user;

#[tokio::test]
async fn authenticated_call_during_discovery() {
    let ports = live_ports();
    let (server, mut tasks) = oauth_catalog().await;
    let slow =
        serde_json::from_str(r#"{"server_id":"slow","name":"slow","transport":"http"}"#).unwrap();
    let registry = &ports.mcp.core.registry;
    *registry.servers.write().await = registry_with(slow, vec![server.clone()]);
    let blocked = Arc::new(Pending(Notify::new(), Notify::new()));
    let lister: Arc<dyn BoxedToolLister> = Arc::<Pending>::clone(&blocked);
    let Ok(()) = registry.lister.lister.set(lister) else {
        panic!("lister already installed");
    };
    startup::start_discovery(registry);
    let active = registry.parts.tasks.len();
    startup::install(registry, &ports.upstream.listing);
    assert_eq!(registry.parts.tasks.len(), active);
    timeout(Duration::from_secs(5), blocked.0.notified())
        .await
        .unwrap();
    let key = authorized_user();
    list_as_user(&ports, &server, &key).await;
    let completed = timeout(
        Duration::from_secs(10),
        Box::pin(ready_and_warm(&ports, &server, &key, "serialize")),
    )
    .await;
    blocked.1.notify_one();
    completed.unwrap();
    tasks.shutdown().await;
    registry.reload_servers_from_database().await.unwrap();
    assert!(
        !registry
            .owners
            .read()
            .unwrap()
            .mapping
            .contains_key("serialize")
    );
}

#[tokio::test]
async fn first_call_owner_collision() {
    let ports = live_ports();
    let (server, mut tasks) = oauth_catalog().await;
    let other =
        serde_json::from_str(r#"{"server_id":"other","name":"other","transport":"http"}"#).unwrap();
    let registry = &ports.mcp.core.registry;
    *registry.servers.write().await = registry_with(other, vec![server.clone()]);
    let name = "toolsrv-serialize";
    registry
        .owners
        .write()
        .unwrap()
        .mapping
        .insert(name.to_owned(), "other".to_owned());
    let key = authorized_user();
    Box::pin(ready_and_warm(&ports, &server, &key, name)).await;
    assert_eq!(registry.owners.read().unwrap().mapping[name], "toolsrv");
    tasks.shutdown().await;
}

async fn ready_and_warm(ports: &Ports, server: &MCPServer, caller: &UserAPIKeyAuth, name: &str) {
    let data = RequestData::new();
    let raw = [
        ("mcp-session-id".to_owned(), SecretString::from("session")),
        (
            "x-litellm-api-key".to_owned(),
            SecretString::from("admission"),
        ),
        (
            "authorization".to_owned(),
            SecretString::from("Bearer user-token"),
        ),
    ];
    let oauth = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer user-token"),
    )]);
    let log = Details::from(&data);
    let direct = ExecuteToolCall {
        name,
        arguments: &data,
        root: Some("/tenant"),
        log: &log,
        client_ip: None,
        allowed_servers: slice::from_ref(server),
        requested_server_id: "toolsrv",
        auth: Some(caller),
        mcp_auth_header: None,
        server_auth_headers: &BTreeMap::new(),
        oauth2_headers: Some(&oauth),
        raw_headers: &raw,
        guardrail_context: &GuardrailContext::default(),
        request_data: &data,
        start_time: Utc::now().fixed_offset(),
    };
    let result = Box::pin(ports.execute_mcp_tool(direct)).await.unwrap();
    let ToolCallResult::Complete(answer) = result else {
        panic!("serialize requires no further input")
    };
    check_session(&log, &answer);
    warm_nested(ports, caller, BTreeMap::from(raw), &oauth).await;
}
async fn warm_nested(
    ports: &Ports,
    caller: &UserAPIKeyAuth,
    raw: BTreeMap<String, SecretString>,
    oauth: &BTreeMap<String, SecretString>,
) {
    let data = RequestData::new();
    let registry = &ports.mcp.core.registry;
    registry.owners.write().unwrap().mapping.clear();
    let nested = TestLog(Details::from(&data));
    let input = VirtualToolCallRequest {
        tool_name: "toolsrv-serialize",
        arguments: &data,
        root: Some("/tenant"),
        log: &nested,
        client_ip: None,
        auth: caller,
        mcp: &McpRequestHeaders {
            raw_headers: raw,
            mcp_auth_header: None,
            server_auth_headers: BTreeMap::new(),
        },
        oauth2_headers: oauth,
        guardrail_context: &GuardrailContext::default(),
        request_data: &data,
    };
    let answer = Box::pin(ports.virtual_tool_call(input)).await.unwrap();
    check_session(&nested.0, &answer);
    assert_eq!(
        registry.owners.read().unwrap().mapping["serialize"],
        "toolsrv"
    );
}

fn check_session(log: &Details<'_>, answer: &ToolReply) {
    assert!(!answer.is_error);
    assert!(
        matches!(answer.content.as_slice(), [ReplyBlock::Text(block)] if block.text == "serialized by toolsrv")
    );
    let details = serde_json::to_value(log.call_details().unwrap()).unwrap();
    let tool = &details["mcp_tool_call_metadata"];
    assert_eq!(tool["mcp_session_id"], "session");
    assert_eq!(tool["namespaced_tool_name"], "toolsrv/serialize");
    assert_eq!(
        tool["mcp_server_cost_info"]["input_cost_per_token"],
        0.5_f64
    );
}

use crate::api::mcp_rest_tool_execution::ports::VirtualSearchCall;
use crate::app::{callbacks::start, tests::started_state};
use betterlite_config::loader::ConfigLoader;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_server_mcp::mcp::tool_search::MCP_TOOL_SEARCH_TOOL_NAME;

#[rstest]
#[case("metadata")]
#[case("team_metadata")]
#[case("project_metadata")]
#[tokio::test]
async fn scanned_without_spend_log(#[case] bucket: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "guardrails:
  - guardrail_name: filter
    litellm_params:
      guardrail: litellm_content_filter
      mode: pre_mcp_call
      default_on: false
      blocked_words: [{keyword: Return, action: BLOCK}]",
    )
    .unwrap();
    let state = started_state(&config).await;
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&state).await.unwrap();
    let ports = ports_for(&state);
    let (server, mut tasks) = catalog_server().await;
    *ports.mcp.core.registry.servers.write().await = registry_with(server.clone(), Vec::new());
    let mut record:BTreeMap<String,JsonData>=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"],"mcp_tool_search_enabled":true}}"#).unwrap();
    let safe = UserAPIKeyAuth::construct(AuthInput::Dict(record.clone())).unwrap();
    record.insert(
        bucket.to_owned(),
        serde_json::from_str(r#"{"guardrails":["filter"]}"#).unwrap(),
    );
    let restricted = UserAPIKeyAuth::construct(AuthInput::Dict(record)).unwrap();
    Box::pin(check_scan(&ports, &server, &safe, true)).await;
    Box::pin(check_scan(&ports, &server, &restricted, false)).await;
    tasks.shutdown().await;
}

async fn check_scan(ports: &Ports, server: &MCPServer, caller: &UserAPIKeyAuth, visible: bool) {
    let input = ServerToolsRequest {
        server,
        user_auth: Some(caller),
        root: None,
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        server_auth_header: None,
        extra_headers: None,
        guardrails: true,
    };
    let catalog = ports.list_server_tools(input).await.unwrap();
    assert_eq!(catalog.iter().any(|tool| tool.name == "serialize"), visible);
    let search = VirtualSearchCall {
        tool_name: MCP_TOOL_SEARCH_TOOL_NAME,
        query: "serialize",
        auth: caller,
        root: None,
        client_ip: None,
        top_k: None,
        mcp: &McpRequestHeaders {
            raw_headers: BTreeMap::new(),
            server_auth_headers: BTreeMap::new(),
            mcp_auth_header: None,
        },
        oauth2_headers: &BTreeMap::new(),
    };
    let reply = ports.virtual_search(search).await.unwrap();
    assert!(!reply.is_error);
    assert_eq!(
        serde_json::to_string(&reply.content)
            .unwrap()
            .contains("serialize"),
        visible
    );
}

async fn list_as_user(ports: &Ports, server: &MCPServer, key: &UserAPIKeyAuth) {
    let input = ServerToolsRequest {
        root: Some("/tenant"),
        server,
        extra_headers: Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer user-token".to_owned(),
        )])),
        server_auth_header: None,
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        user_auth: Some(key),
        guardrails: true,
    };
    let tools = ports.list_server_tools(input).await.unwrap();
    assert_eq!(tools.first().unwrap().name, "serialize");
    assert_eq!(
        ports.mcp.core.registry.owners.read().unwrap().mapping["toolsrv-serialize"],
        "toolsrv"
    );
}

#[tokio::test]
async fn byok_forwards_supplied_header() {
    let (mut server, mut tasks) = catalog_server().await;
    server.fields.is_byok = true;
    let ports = live_ports();
    let supplied = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer supplied"),
    )]);
    let input = ServerToolsRequest {
        server: &server,
        root: None,
        server_auth_header: Some(ServerAuthHeader::PerServer(supplied)),
        extra_headers: Some(BTreeMap::from([(
            "x-test-byok".to_owned(),
            "yes".to_owned(),
        )])),
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        user_auth: None,
        guardrails: true,
    };
    let tools = ports.list_server_tools(input).await.unwrap();
    assert_eq!(tools.first().unwrap().name, "serialize");
    tasks.shutdown().await;
}

use super::super::tests::register_local;

#[tokio::test]
async fn byok_openapi_catalog_without_credentials() {
    let ports = live_ports();
    let server: MCPServer = serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","is_byok":true,"url":"https://upstream.test","spec_path":"tools.json"}"#).unwrap();
    let registry = &ports.mcp.core.registry;
    register_local(registry, server.clone(), "serialize", "toolsrv-serialize").await;
    registry
        .byok_credentials
        .cache_byok_credential("user", "toolsrv", None);
    let caller = authorized_user();
    let request = ServerToolsRequest {
        server: &server,
        root: Some("/tenant"),
        server_auth_header: None,
        extra_headers: None,
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        user_auth: Some(&caller),
        guardrails: true,
    };
    let tools = ports.list_server_tools(request).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools.first().unwrap().name, "serialize");
}

#[rstest]
#[case::stored(None, None, "cached")]
#[case::supplied(None, Some("supplied"), "supplied")]
#[case::oauth(Some(MCPAuth::Oauth2), None, "")]
#[tokio::test]
async fn listing_credential_precedence(
    #[case] kind: Option<MCPAuth>,
    #[case] supplied: Option<&str>,
    #[case] expected: &str,
) {
    let ports = live_ports();
    ports
        .mcp
        .core
        .registry
        .byok_credentials
        .cache_byok_credential("user", "toolsrv", Some(SecretString::from("cached")));
    let mut server = tool_server();
    server.fields.is_byok = true;
    server.fields.auth_type = kind;
    let caller = authorized_user();
    let raw = BTreeMap::new();
    let mut listing = ServerListing::from(ServerToolsRequest {
        server: &server,
        root: Some("/tenant"),
        server_auth_header: supplied
            .map(|token| ServerAuthHeader::Shared(SecretString::from(token.to_owned()))),
        extra_headers: None,
        raw_headers: &raw,
        client_ip: None,
        user_auth: Some(&caller),
        guardrails: true,
    });
    listing.resolve_byok(&ports).await.unwrap();
    let request = listing.request(&Logging, "/gateway");
    assert_eq!(request.caller.root_path, "/tenant");
    let actual = match request.mcp_auth_header {
        Some(AuthValue::Text(token)) => token.expose_secret(),
        None => "",
        Some(AuthValue::Headers(_)) => panic!("unexpected named headers"),
    };
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn listing_challenge_keeps_effective_root() {
    let ports = live_ports();
    let server = serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","url":"https://upstream.test","spec_path":"tools.json","auth_type":"oauth2","oauth2_flow":"authorization_code"}"#).unwrap();
    let caller = authorized_user();
    let request = ServerToolsRequest {
        server: &server,
        root: Some("/tenant"),
        server_auth_header: None,
        extra_headers: None,
        raw_headers: &BTreeMap::new(),
        client_ip: None,
        user_auth: Some(&caller),
        guardrails: true,
    };
    let failure = ports.list_server_tools(request).await.unwrap_err();
    let ToolFetchError::UpstreamAuth(challenge) = failure else {
        panic!("missing authorization challenge")
    };
    assert_eq!(challenge.status_code, 401);
    assert_eq!(
        challenge.www_authenticate.as_deref(),
        Some(
            "Bearer resource_metadata=\"/tenant/.well-known/oauth-protected-resource/mcp/toolsrv\""
        )
    );
}

#[tokio::test]
async fn reload_keeps_authenticated_owner() {
    use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin as _;
    use serde_json::json;
    use std::fs;
    use tempfile::NamedTempFile;

    let ports = live_ports();
    let registry = &ports.mcp.core.registry;
    let (server, mut tasks) = oauth_catalog().await;
    *registry.servers.write().await = registry_with(server.clone(), Vec::new());
    let spec = NamedTempFile::new().unwrap();
    let document = json!({
        "openapi":"3.0.3","info":{"title":"Archive","version":"1"},
        "paths":{"/items":{"get":{"operationId":"toolsrv-serialize","responses":{"200":{"description":"ok"}}}}}
    });
    fs::write(spec.path(), document.to_string()).unwrap();
    let servers = json!({"archive":{"transport":"http","url":"https://archive.test","spec_path":spec.path()}});
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let name = "toolsrv-serialize";
    let owner = |tool: &str| registry.owners.read().unwrap().mapping[tool].clone();
    assert_eq!(owner(name), "archive");
    let key = authorized_user();
    list_as_user(&ports, &server, &key).await;
    registry.reload_servers_from_database().await.unwrap();
    assert_eq!(owner(name), "toolsrv");
    let row = serde_json::from_value(json!({"server_id":"retiring","server_name":"archive",
        "alias":"backup","transport":"http","url":"https://backup.test"}))
    .unwrap();
    registry.add(&row).await.unwrap();
    registry.reload_servers_from_database().await.unwrap();
    assert_eq!(owner(name), "toolsrv");
    assert_eq!(owner("archive-toolsrv-serialize"), "archive");
    Box::pin(ready_and_warm(&ports, &server, &key, name)).await;
    tasks.shutdown().await;
}
