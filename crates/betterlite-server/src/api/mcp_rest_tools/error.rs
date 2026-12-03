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
    #[error("{0}")]
    Internal(String),
}
