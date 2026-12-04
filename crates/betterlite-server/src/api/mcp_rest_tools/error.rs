use betterlite_db::mcp_stored_contracts::pinned::PinnedError;
use betterlite_mcp::auth::object_permission_hydration::record::AuthDecodeError;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::wire_compat::errors::{ServerListError, UpstreamAuthError};
use thiserror::Error;

use super::ports::ListFault;

#[derive(Debug, Error)]
pub enum ToolFilterError {
    #[error("{0}")]
    Permission(String),
}

#[derive(Debug, Error)]
pub enum ToolFetchError {
    #[error(transparent)]
    UpstreamAuth(#[from] UpstreamAuthError),
    #[error(transparent)]
    Listed(#[from] ServerListError<ListFault>),
}

#[derive(Debug, Error)]
pub enum ToolListError {
    #[error(transparent)]
    Fetch(#[from] ToolFetchError),
    #[error(transparent)]
    Access(#[from] RestAccessError),
    #[error(transparent)]
    Filter(#[from] ToolFilterError),
    #[error("the caller's auth record is not readable: {0}")]
    AuthDecode(#[from] AuthDecodeError),
    #[error("a stored MCP record is not readable as JSON: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("the pinned tool catalog is not representable: {0}")]
    Pinned(#[from] PinnedError),
}
