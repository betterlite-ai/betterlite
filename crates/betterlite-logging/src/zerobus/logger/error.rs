use thiserror::Error;

use super::connection::ConnectionError;
use crate::logging_failure::FailureError;
use crate::registry::catalog::CatalogError;
use crate::zerobus::row::error::TraceRowError;

#[derive(Debug, Error)]
pub(super) enum EnqueueError {
    #[error("the standard logging payload could not be read: {0}")]
    Details(#[from] FailureError),
    #[error("the standard logging row could not be built: {0}")]
    Row(#[from] TraceRowError),
}

#[derive(Debug, Error)]
pub enum InitError {
    #[error(transparent)]
    Connection(#[from] ConnectionError),
    #[error(transparent)]
    Runtime(#[from] CatalogError),
}
