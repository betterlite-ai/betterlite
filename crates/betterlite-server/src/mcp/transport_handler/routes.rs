mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, State};
use axum::http::Request;
use axum::http::Response;
use axum::routing::any;
use axum::routing::get;
use axum::routing::post;
use serde::Serialize;

use super::McpForwardScope;
use super::McpTransport;
use super::TransportPorts;
use super::errors::http_exception_response;

// the /mcp sub app's own routes, and the catch all that every other /mcp path reaches
pub const ENABLED_PATH: &str = "/mcp/enabled";
pub const SSE_PATH: &str = "/mcp/sse";
pub const SSE_SLASH_PATH: &str = "/mcp/sse/";
pub const SSE_MESSAGES_PATH: &str = "/mcp/sse/messages";
pub const SSE_MESSAGES_SLASH_PATH: &str = "/mcp/sse/messages/";
pub const MCP_ROOT_PATH: &str = "/mcp/";
pub const MCP_WILDCARD_PATH: &str = "/mcp/{*rest}";

#[derive(Serialize)]
struct EnabledBody {
    enabled: bool,
}

// mcp_app_routes: the sub app LiteLLM mounts at /mcp, with the legacy SSE paths and the streamable fallthrough
pub fn mcp_app_routes<Ports>(transport: Arc<McpTransport<Ports>>) -> Router
where
    Ports: TransportPorts,
{
    Router::new()
        // get_mcp_server_enabled: MCP is always built in
        .route(
            ENABLED_PATH,
            get(|| async { Json(EnabledBody { enabled: true }) }),
        )
        .route(SSE_PATH, get(mcp_endpoint::<Ports>))
        .route(SSE_SLASH_PATH, get(mcp_endpoint::<Ports>))
        .route(SSE_MESSAGES_PATH, post(mcp_endpoint::<Ports>))
        .route(SSE_MESSAGES_SLASH_PATH, post(mcp_endpoint::<Ports>))
        .route(MCP_ROOT_PATH, any(mcp_endpoint::<Ports>))
        .route(MCP_WILDCARD_PATH, any(mcp_endpoint::<Ports>))
        .with_state(transport)
}

// the template the router matched says which transport owns the request, so the table stays the only route list
async fn mcp_endpoint<Ports>(
    State(transport): State<Arc<McpTransport<Ports>>>,
    matched: MatchedPath,
    request: Request<Body>,
) -> Response<Body>
where
    Ports: TransportPorts,
{
    let path = request.uri().path().to_owned();
    let streamable = matched.as_str() == MCP_ROOT_PATH || matched.as_str() == MCP_WILDCARD_PATH;
    let handled = if streamable {
        transport
            .handle(request, &path, None, McpForwardScope::None)
            .await
    } else {
        transport.handle_sse(request).await
    };
    match handled {
        Ok(response) => response,
        Err(error) => http_exception_response(&error),
    }
}
