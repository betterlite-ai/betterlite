#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use axum::{Router, routing::post};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::faults::list_outcomes::{
    ListCarrier, ListFaultCategory, list_fault_http_status,
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::debug::preview::describe_upstream_http_failure;
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_mcp::mcp::tool_listing::error::{Failure, ListingError};
use betterlite_server_mcp::mcp::tool_listing::fetch::ToolFetcher as _;
use betterlite_server_mcp::mcp::upstream_client::ClientRequest;
use betterlite_test_ports::refused_port::RefusedPort;
use http::{HeaderMap, Method, StatusCode, header::AUTHORIZATION};
use rmcp::model::{
    ErrorData, InitializeRequestParams, JsonObject, ListToolsResult, PaginatedRequestParams,
    ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tokio::time::sleep;

use super::super::{McpUpstream, failure::Diagnostic};
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::state::ServerState;

type Handshake = Arc<OnceCell<Arc<InitializeRequestParams>>>;

struct Weather(Handshake);

impl ServerHandler for Weather {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
            .with_instructions("Supply a city")
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        let _first = self.0.set(context.peer.peer_info().unwrap());
        ready(Ok(ListToolsResult::with_all_items(vec![
            Tool::new("forecast", "Future weather", JsonObject::new()),
            Tool::new("history", "Past weather", JsonObject::new()),
        ])))
    }
}

fn router(handshake: Handshake) -> Router {
    let service: StreamableHttpService<Weather, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Weather(Arc::clone(&handshake))),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    Router::new().nest_service("/mcp", service)
}

pub(super) async fn start<Configure>(
    mcp: &McpState,
    configure: Configure,
) -> (MCPServer, JoinSet<()>, Handshake)
where
    Configure: FnOnce(&mut MCPServer),
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    let handshake = Arc::default();
    let app = router(Arc::clone(&handshake));
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mut server: MCPServer = serde_json::from_str(
        r#"{"server_id":"weather","name":"Weather tools","transport":"http"}"#,
    )
    .unwrap();
    server.fields.url = Some(format!("http://{address}/mcp"));
    configure(&mut server);
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *mcp.core.registry.servers.write().await =
        ServerRegistry::new(settings, vec![server.clone()], Vec::new());
    (server, tasks, handshake)
}

pub(super) async fn fetch(upstream: &McpUpstream, server: &MCPServer) -> Vec<String> {
    let input = ListingRequest::default();
    let mut request = ClientRequest {
        server,
        mcp_auth_header: None,
        extra_headers: input.extra_headers,
        stdio_env: None,
        subject_token: None,
        caller: input.caller,
        protocol_override: None,
    };
    let prepared = upstream
        .clients
        .create_client(&mut request, &mut McpContext::default())
        .await
        .unwrap();
    let listing = &upstream.listing;
    let fetched = Box::pin(listing.fetcher.fetch(prepared, listing.timeout))
        .await
        .unwrap();
    assert_eq!(fetched.instructions.as_deref(), Some("Supply a city"));
    fetched.tools.into_iter().map(|tool| tool.name).collect()
}

async fn rejecting_proxy() -> (Arc<ServerState>, JoinSet<()>) {
    let proxy = Router::new().route(
        "/private",
        post(|headers: HeaderMap| async move {
            assert_eq!(headers[AUTHORIZATION], "Bearer orchid");
            (StatusCode::FORBIDDEN, r#"{"message":"orchid refused"}"#)
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, proxy).await.unwrap();
    });
    let config = empty_config();
    let env = BTreeMap::from([("HTTP_PROXY".to_owned(), format!("http://{address}"))]);
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let trust = &config.litellm_settings.proxy_trust;
    shared.http.policy = Arc::new(ProxyPolicy::resolve(trust, &env).unwrap());
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    (Arc::new(state), tasks)
}

#[tokio::test]
async fn shared_proxy_and_capture_reach_the_sdk() {
    let (state, mut tasks) = rejecting_proxy().await;
    let mcp = McpState::shared(&state);
    let listing = &mcp.upstream.as_ref().unwrap().listing;
    let server = serde_json::from_str(
        r#"{"server_id":"denied","name":"denied","transport":"http","url":"http://upstream.invalid/private"}"#,
    ).unwrap();
    let mut input = ListingRequest::default();
    input.extra_headers.insert(
        "Authorization".to_owned(),
        SecretString::from("Bearer orchid"),
    );
    let ListingError::Failed { source, carrier } =
        Box::pin(listing.server_tools(&server, &input, &mut McpContext::default()))
            .await
            .unwrap_err();
    tasks.shutdown().await;
    assert!(matches!(
        carrier,
        ListCarrier::UpstreamAuth {
            status_code: 403,
            ..
        }
    ));
    let error = if let Failure::Session(SessionError::Stream(stream)) = source.as_ref() {
        stream.source_error()
    } else if let Failure::Session(SessionError::Runtime(runtime)) = source.as_ref() {
        runtime
    } else {
        panic!("expected an HTTP refusal, got {source}")
    };
    let diagnostic = Diagnostic::from(error.as_ref());
    let line = describe_upstream_http_failure(&diagnostic, &listing.redactor).unwrap();
    assert!(line.starts_with("POST http://upstream.invalid/ -> HTTP 403 |"));
    assert!(line.ends_with(r#"response body: {"message":"REDACTED refused"}"#));
    assert!(!line.contains("orchid"));
}

async fn native_failure(
    url: String,
    category: ListFaultCategory,
    status: u16,
) -> Arc<McpHttpError> {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let listing = &mcp.upstream.as_ref().unwrap().listing;
    let mut server: MCPServer = serde_json::from_str(
        r#"{"server_id":"weather","name":"weather","transport":"http","timeout":1.0}"#,
    )
    .unwrap();
    server.fields.url = Some(url);
    let input = ListingRequest::default();
    let ListingError::Failed { source, carrier } =
        Box::pin(listing.server_tools(&server, &input, &mut McpContext::default()))
            .await
            .unwrap_err();
    let ListCarrier::ServerList { fault, .. } = carrier else {
        panic!("expected a transport fault");
    };
    assert_eq!(fault.tag, category);
    assert_eq!(list_fault_http_status(&fault), status);
    let Failure::Session(SessionError::Runtime(error)) = source.as_ref() else {
        panic!("expected a runtime failure, got {source}");
    };
    let SdkError::Http(http) = error.as_ref() else {
        panic!("expected the original HTTP failure, got {error}");
    };
    Arc::clone(http)
}

#[tokio::test]
async fn refused_connection_maps_to_502() {
    let refused = RefusedPort::bind().unwrap();
    let error = native_failure(
        format!("http://{}/mcp", refused.address),
        ListFaultCategory::Unreachable,
        502,
    )
    .await;
    assert!(matches!(error.as_ref(), McpHttpError::Connect(_)));
}

// Delay the initialized notification so only the HTTP read deadline applies.
async fn stall_notification(request: Request, next: Next) -> Response {
    if request.method() == Method::POST && request.headers().contains_key("mcp-session-id") {
        sleep(Duration::from_secs(2)).await;
    }
    next.run(request).await
}

#[tokio::test]
async fn http_timeout_maps_to_504() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(Arc::default()).layer(from_fn(stall_notification));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let error = native_failure(
        format!("http://{address}/mcp"),
        ListFaultCategory::Timeout,
        504,
    )
    .await;
    tasks.shutdown().await;
    assert!(matches!(error.as_ref(), McpHttpError::HeadTimeout(_)));
}
