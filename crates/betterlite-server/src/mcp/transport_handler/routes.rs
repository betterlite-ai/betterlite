mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::Request;
use axum::http::Response;
use axum::routing::any;
use axum::routing::get;
use axum::routing::post;
use serde::Serialize;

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
pub fn mcp_app_routes<Ports: TransportPorts>(transport: Arc<McpTransport<Ports>>) -> Router {
    Router::new()
        .route(ENABLED_PATH, get(enabled))
        .route(SSE_PATH, get(sse_endpoint::<Ports>))
        .route(SSE_SLASH_PATH, get(sse_endpoint::<Ports>))
        .route(SSE_MESSAGES_PATH, post(sse_endpoint::<Ports>))
        .route(SSE_MESSAGES_SLASH_PATH, post(sse_endpoint::<Ports>))
        .route(MCP_ROOT_PATH, any(streamable_endpoint::<Ports>))
        .route(MCP_WILDCARD_PATH, any(streamable_endpoint::<Ports>))
        .with_state(transport)
}

// get_mcp_server_enabled: MCP is always built in
async fn enabled() -> Json<EnabledBody> {
    Json(EnabledBody { enabled: true })
}

async fn sse_endpoint<Ports: TransportPorts>(
    State(transport): State<Arc<McpTransport<Ports>>>,
    request: Request<Body>,
) -> Response<Body> {
    match transport.handle_sse(request).await {
        Ok(response) => response,
        Err(error) => http_exception_response(&error),
    }
}

async fn streamable_endpoint<Ports: TransportPorts>(
    State(transport): State<Arc<McpTransport<Ports>>>,
    request: Request<Body>,
) -> Response<Body> {
    let rewritten_path = request.uri().path().to_owned();
    let handled = transport
        .handle(request, &rewritten_path, None, false, None)
        .await;
    match handled {
        Ok(response) => response,
        Err(error) => http_exception_response(&error),
    }
}
