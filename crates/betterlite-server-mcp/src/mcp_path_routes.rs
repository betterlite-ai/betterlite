pub mod error;
pub mod handler;
pub mod lookups;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{Request, Response};
use axum::routing::{MethodFilter, on};

use self::error::McpPathRouteError;
use self::handler::{McpStreamHandler, relay_mcp_response};
use self::lookups::{McpPathLookups, is_access_group_cached, resolve_csv_tokens};
use crate::mcp::transport_handler::McpForwardScope;

pub const MCP_PATH: &str = "/mcp";
pub const MCP_PROXY_PATH: &str = "/mcp/proxy";
pub const TOOLSET_MCP_PATH: &str = "/toolset/{toolset_name}/mcp";
pub const NAMED_MCP_PATH: &str = "/{mcp_server_name}/mcp";

// The transport behind every rewritten path plus the reads the four path routes resolve names through
#[derive(Clone)]
pub struct McpPathRoutesState {
    pub handler: Arc<dyn McpStreamHandler>,
    pub lookups: Arc<dyn McpPathLookups>,
}

// What a /{name}/mcp segment resolved to: a server list path segment, or one toolset id
enum NamedTarget {
    Server(String),
    Toolset(String),
}

// LiteLLM declares /mcp/proxy, /mcp, /toolset/{name}/mcp and /{name}/mcp in this order
pub fn routes(state: McpPathRoutesState) -> Router {
    let methods = MethodFilter::GET
        .or(MethodFilter::POST)
        .or(MethodFilter::PUT)
        .or(MethodFilter::DELETE)
        .or(MethodFilter::PATCH)
        .or(MethodFilter::OPTIONS)
        .or(MethodFilter::HEAD);
    Router::new()
        .route(MCP_PROXY_PATH, on(methods, proxy_mcp))
        .route(MCP_PATH, on(methods, aggregate_mcp))
        .route(TOOLSET_MCP_PATH, on(methods, toolset_mcp))
        .route(NAMED_MCP_PATH, on(methods, named_mcp))
        .with_state(state)
}

// proxy_mcp_route: the proxy mode scope and the rewritten /mcp path, with the original path kept
async fn proxy_mcp(
    State(state): State<McpPathRoutesState>,
    request: Request<Body>,
) -> Response<Body> {
    let original_path = request.uri().path().to_owned();
    let scope = McpForwardScope::Proxy;
    relay_mcp_response(
        state.handler.as_ref(),
        request,
        MCP_PATH,
        Some(&original_path),
        scope,
    )
    .await
}

// aggregate_mcp_route: the bare /mcp spelling, so the mount's prefix never answers 307
async fn aggregate_mcp(
    State(state): State<McpPathRoutesState>,
    request: Request<Body>,
) -> Response<Body> {
    let original_path = request.uri().path().to_owned();
    let scope = McpForwardScope::None;
    relay_mcp_response(
        state.handler.as_ref(),
        request,
        MCP_PATH,
        Some(&original_path),
        scope,
    )
    .await
}

// toolset_mcp_route: LiteLLM sets no original path here, so challenges keep the rewritten /mcp
async fn toolset_mcp(
    State(state): State<McpPathRoutesState>,
    Path(toolset_name): Path<String>,
    request: Request<Body>,
) -> Response<Body> {
    match toolset_scope_id(state.lookups.as_ref(), &toolset_name).await {
        Ok(toolset_id) => {
            let scope = McpForwardScope::Toolset(toolset_id);
            relay_mcp_response(state.handler.as_ref(), request, MCP_PATH, None, scope).await
        }
        Err(failure) => failure.response(),
    }
}

// the toolset route's lookup: a database is required, a missing toolset is a 404, a fault a 500
async fn toolset_scope_id(
    lookups: &dyn McpPathLookups,
    toolset_name: &str,
) -> Result<String, McpPathRouteError> {
    if !lookups.has_database() {
        return Err(McpPathRouteError::DatabaseUnavailable);
    }
    match lookups.toolset_by_name_cached(toolset_name).await {
        Ok(Some(toolset)) => Ok(toolset.toolset_id),
        Ok(None) => Err(McpPathRouteError::ToolsetNotFound {
            toolset_name: toolset_name.to_owned(),
        }),
        Err(source) => {
            tracing::error!("Error handling toolset MCP route for {toolset_name}: {source}");
            Err(McpPathRouteError::Internal { source })
        }
    }
}

// dynamic_mcp_route: a server, a comma list, a toolset or an access group, in LiteLLM's order
async fn named_mcp(
    State(state): State<McpPathRoutesState>,
    Path(server_name): Path<String>,
    request: Request<Body>,
) -> Response<Body> {
    let original_path = request.uri().path().to_owned();
    let (parts, body) = request.into_parts();
    let client_ip = state.lookups.client_ip(&parts);
    let rebuilt = Request::from_parts(parts, body);
    let target = named_target(state.lookups.as_ref(), &server_name, client_ip.as_deref()).await;
    match target {
        Ok(NamedTarget::Server(segment)) => {
            let rewritten_path = format!("/mcp/{segment}");
            let scope = McpForwardScope::None;
            relay_mcp_response(
                state.handler.as_ref(),
                rebuilt,
                &rewritten_path,
                Some(&original_path),
                scope,
            )
            .await
        }
        Ok(NamedTarget::Toolset(toolset_id)) => {
            let scope = McpForwardScope::Toolset(toolset_id);
            relay_mcp_response(
                state.handler.as_ref(),
                rebuilt,
                MCP_PATH,
                Some(&original_path),
                scope,
            )
            .await
        }
        Err(failure) => failure.response(),
    }
}

// the comma branch short-circuits before any toolset read, so a comma name never reaches the database
async fn named_target(
    lookups: &dyn McpPathLookups,
    server_name: &str,
    client_ip: Option<&str>,
) -> Result<NamedTarget, McpPathRouteError> {
    if lookups.server_by_name(server_name, client_ip).await {
        return Ok(NamedTarget::Server(server_name.to_owned()));
    }
    if server_name.contains(',') {
        let tokens = resolve_csv_tokens(server_name, client_ip, lookups).await;
        if tokens.is_empty() {
            return Err(McpPathRouteError::CsvUnresolved {
                segment: server_name.to_owned(),
            });
        }
        return Ok(NamedTarget::Server(tokens.join(",")));
    }
    if lookups.has_database() {
        match lookups.toolset_by_name_cached(server_name).await {
            Ok(Some(toolset)) => return Ok(NamedTarget::Toolset(toolset.toolset_id)),
            Ok(None) => {}
            Err(source) => {
                tracing::error!("Error handling dynamic MCP route for {server_name}: {source}");
                return Err(McpPathRouteError::Internal { source });
            }
        }
    }
    if is_access_group_cached(server_name, lookups).await {
        return Ok(NamedTarget::Server(server_name.to_owned()));
    }
    Err(McpPathRouteError::NamedNotFound {
        server_name: server_name.to_owned(),
    })
}
