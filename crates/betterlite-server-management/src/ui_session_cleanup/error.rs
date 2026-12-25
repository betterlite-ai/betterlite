use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;

use crate::key_delete::error::KeyDeleteError;

#[derive(Debug, thiserror::Error)]
pub enum ExpiredRowsError {
    #[error("the expired session key query failed")]
    Database(#[source] DbError),
    #[error("an expired session key row did not decode")]
    Decode(#[source] TokenDecodeError),
}

#[derive(Debug, thiserror::Error)]
pub enum SessionDeletionError {
    #[error(transparent)]
    Delete(#[from] KeyDeleteError),
    #[error("the deletion response could not be encoded")]
    Response(#[source] serde_json::Error),
}

impl SessionDeletionError {
    // every body exception whose status_code is 404 is the debug-level raced-delete case
    #[must_use]
    pub const fn is_not_found(&self) -> bool {
        match self {
            Self::Delete(error) => error.status_code() == 404,
            Self::Response(_) => false,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the cleanup job lock failed: {message}")]
pub struct CleanupLockError {
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
#[error("the deleted key hook failed: {message}")]
pub struct HookError {
    pub message: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CleanupError {
    #[error("the cleanup job lock could not be released")]
    Release(#[source] CleanupLockError),
}
