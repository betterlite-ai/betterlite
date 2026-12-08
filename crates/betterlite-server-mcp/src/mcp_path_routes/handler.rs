use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use tokio::time::timeout;

use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_handler::errors::http_exception_response;
use crate::mcp::transport_handler::{McpForwardScope, McpTransport, TransportPorts};

pub const MCP_HEADER_TIMEOUT: Duration = Duration::from_secs(30);

// The streamable handler every rewritten path reaches; B8728 mounts McpTransport as this port
#[async_trait]
pub trait McpStreamHandler: Send + Sync {
    async fn forward(
        &self,
        request: Request<Body>,
        rewritten_path: &str,
        original_path: Option<&str>,
        scope: McpForwardScope,
    ) -> Result<Response<Body>, McpHttpError>;
}

#[async_trait]
impl<Ports> McpStreamHandler for McpTransport<Ports>
where
    Ports: TransportPorts,
{
    async fn forward(
        &self,
        request: Request<Body>,
        rewritten_path: &str,
        original_path: Option<&str>,
        scope: McpForwardScope,
    ) -> Result<Response<Body>, McpHttpError> {
        self.handle(request, rewritten_path, original_path, scope)
            .await
    }
}

// _stream_mcp_asgi_response: wait 30 seconds for the head, then relay the streaming body
pub async fn relay_mcp_response<Handler>(
    handler: &Handler,
    request: Request<Body>,
    rewritten_path: &str,
    original_path: Option<&str>,
    scope: McpForwardScope,
) -> Response<Body>
where
    Handler: McpStreamHandler + ?Sized,
{
    let answered = timeout(
        MCP_HEADER_TIMEOUT,
        handler.forward(request, rewritten_path, original_path, scope),
    )
    .await;
    match answered {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => http_exception_response(&error),
        Err(_elapsed) => timeout_response(),
    }
}

// the header wait's refusal, cancelled handler included: dropping the forward future stops it
fn timeout_response() -> Response<Body> {
    http_exception_response(&McpHttpError {
        status: StatusCode::GATEWAY_TIMEOUT.as_u16(),
        detail: JsonValue::String("MCP handler did not respond in time".to_owned()),
        headers: Vec::new(),
    })
}
