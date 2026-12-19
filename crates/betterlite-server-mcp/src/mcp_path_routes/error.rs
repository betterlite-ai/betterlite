use axum::body::Body;
use axum::http::{Response, StatusCode};
use betterlite_config::sections::mcp_toolset_storage::MCPToolsetStorageError;
use betterlite_config::sections::settings::JsonValue;
use thiserror::Error;

use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_handler::errors::http_exception_response;

// The path routes' refusals, each with LiteLLM's status and detail text
#[derive(Debug, Error)]
pub enum McpPathRouteError {
    #[error("Database not available")]
    DatabaseUnavailable,
    #[error("Toolset '{toolset_name}' not found")]
    ToolsetNotFound { toolset_name: String },
    #[error("No MCP server, toolset, or access group in '{segment}' resolved to a known target")]
    CsvUnresolved { segment: String },
    #[error("MCP server, toolset, or access group '{server_name}' not found")]
    NamedNotFound { server_name: String },
    #[error("Internal server error")]
    Internal {
        #[source]
        source: MCPToolsetStorageError,
    },
}

impl McpPathRouteError {
    // B8591's HTTPException handler: {"detail": ...} with the route's own status
    #[must_use]
    pub fn response(&self) -> Response<Body> {
        let status = match self {
            Self::DatabaseUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::ToolsetNotFound { .. }
            | Self::CsvUnresolved { .. }
            | Self::NamedNotFound { .. } => StatusCode::NOT_FOUND,
            Self::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        };
        http_exception_response(&McpHttpError {
            status: status.as_u16(),
            detail: JsonValue::String(self.to_string()),
            headers: Vec::new(),
        })
    }
}
