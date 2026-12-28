#![cfg(test)]

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::Method,
    middleware::{Next, from_fn},
    response::Response,
};
use betterlite_mcp::server_record::MCPServer as Server;
use rmcp::model::{
    ErrorData, JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
    ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault};
use betterlite_mcp::rest_access::headers::ServerAuthHeader;
use betterlite_server_mcp::mcp::catalog_guard::{
    CatalogAlert,
    types::{MCPServer, MCPTool},
};
use betterlite_server_mcp::mcp::tool_listing::catalog::CatalogLogging;
use betterlite_server_mcp::mcp::tool_listing::error::{Failure, ListingError};
use futures_util::future::BoxFuture;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::{Ports, startup, tests::operation};
use super::ServerListing;
use crate::api::mcp_rest_tools::ports::ToolListPorts as _;
use crate::api::mcp_rest_tools::{
    error::ToolFetchError,
    ports::{FaultTag, ServerToolsRequest},
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_server_mcp::mcp::{
    ops_gateway::backend::{GatewayBackend as _, ListingCall, context_headers},
    ops_listing::backend::DiscoveryKind,
};
use rmcp::model::ListPromptsResult;

struct Logging;

impl CatalogLogging for Logging {
    fn scan<'call>(
        &'call self,
        _server: &'call MCPServer,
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
    let server =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
    let raw = BTreeMap::from([("test-header".to_owned(), "kept".to_owned())]);
    let listing = ServerListing::from(ServerToolsRequest {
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
    assert!(std::ptr::eq(request.caller.auth.unwrap(), &caller));
    assert_eq!(request.caller.client_ip, Some("192.0.2.1"));
    assert_eq!(
        request
            .caller
            .raw_headers
            .first()
            .unwrap()
            .1
            .expose_secret(),
        "kept"
    );
    assert_eq!(
        request
            .extra_headers
            .get("Authorization")
            .unwrap()
            .expose_secret(),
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
    let server =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
    let listing = ServerListing::from(ServerToolsRequest {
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
        source: Box::new(Failure::Connection(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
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
        source: Box::new(Failure::Connection(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused,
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
        let bytes = to_bytes(std::mem::take(request.body_mut()), 8192)
            .await
            .unwrap();
        let packet: Packet = serde_json::from_slice(&bytes).unwrap();
        match packet.method.as_str() {
            "initialize" => assert_eq!(packet.id, Some(1)),
            "tools/list" => assert_eq!(packet.id, Some(2)),
            "prompts/list" => assert!(packet.id.is_some()),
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

#[tokio::test]
async fn rest_keeps_unprefixed_names() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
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
    let mut server: Server =
        serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http"}"#)
            .unwrap();
    server.fields.url = Some(format!("http://{address}/mcp"));
    let raw = BTreeMap::new();
    let input = ServerListing::from(ServerToolsRequest {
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
    let registry = &mcp.core.registry;
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *registry.servers.write().await =
        ServerRegistry::new(settings, vec![server.clone()], Vec::new());
    startup::install(registry, listing);
    assert!(registry.lister.lister.initialized());
    let names = timeout(Duration::from_secs(10), startup_owners(registry))
        .await
        .unwrap();
    assert_eq!(names.get("serialize").unwrap(), "toolsrv");
    assert_eq!(names.get("toolsrv-serialize").unwrap(), "toolsrv");
    let ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
    let data=serde_json::from_str(r#"{"user_id":"user","object_permission":{"object_permission_id":"perm","mcp_servers":["toolsrv"]}}"#).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(data)).unwrap();
    let rest = ServerToolsRequest {
        server: &server,
        server_auth_header: None,
        extra_headers: None,
        raw_headers: &raw,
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
    check_virtual_listing(&ports, context).await;
    tasks.shutdown().await;
    assert_eq!(tools.len(), 1);
    let tool = tools.first().unwrap();
    assert_eq!(tool.name, "serialize");
    assert_eq!(tool.description.as_deref(), Some("Return JSON"));
}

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
use std::{future::pending, time::Duration};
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

    async fn close(&mut self) -> Result<(), SdkError> {
        self.0.take().unwrap().send(()).unwrap();
        Ok(())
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

use super::super::virtual_tools::Gateway;
use betterlite_server_mcp::mcp::{
    ops_execution::types::RequestData,
    ops_gateway::context::OperationContext,
    search_handlers::{
        ports::McpOperations as _,
        types::{CallerScope, McpRequestScope},
    },
};
use tokio::sync::OnceCell;

async fn check_virtual_listing(ports: &Ports, context: OperationContext) {
    let gateway = Gateway {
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
