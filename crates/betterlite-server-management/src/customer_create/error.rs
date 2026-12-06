use betterlite_core::duration::error::DurationError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::{DbError, is_unique_violation};
use betterlite_server_base::management_guards::error::ManagementGuardError;
use thiserror::Error;

use crate::object_permissions::error::ObjectPermissionError;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error(transparent)]
    Table(#[from] TableError),
    #[error("the created row is not a JSON object")]
    NotAnObject,
    #[error("the created row has no {name} column")]
    MissingColumn { name: &'static str },
    #[error("the stored customer row could not be read")]
    Row(#[source] serde_json::Error),
    #[error("the include read returned no customer row")]
    MissingRow,
    #[error("the customer store is unavailable: {message}")]
    Unavailable { message: String },
}

impl StoreError {
    // LiteLLM keys the duplicate answer on the user_id uniqueness text; the adapter keeps the SQLSTATE instead.
    #[must_use]
    pub const fn is_duplicate_user_id(&self) -> bool {
        match self {
            Self::Table(TableError::Database(error)) => is_unique_violation(error),
            Self::Table(_)
            | Self::NotAnObject
            | Self::MissingColumn { .. }
            | Self::Row(_)
            | Self::MissingRow
            | Self::Unavailable { .. } => false,
        }
    }

    #[must_use]
    pub const fn database_error(&self) -> Option<&DbError> {
        match self {
            Self::Table(TableError::Database(error)) => Some(error),
            Self::Table(_)
            | Self::NotAnObject
            | Self::MissingColumn { .. }
            | Self::Row(_)
            | Self::MissingRow
            | Self::Unavailable { .. } => None,
        }
    }
}

#[derive(Debug, Error)]
#[error("the end-user cache eviction failed: {message}")]
pub struct CacheEvictionError {
    pub message: String,
}

#[derive(Debug, Error)]
pub enum BlockError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Cache(#[from] CacheEvictionError),
}

#[derive(Debug, Error)]
pub enum CustomerCreateError {
    #[error(transparent)]
    Guard(#[from] ManagementGuardError),
    #[error("a budget duration's reset offset cannot be stored")]
    ResetOffset,
    #[error(transparent)]
    Duration(#[from] DurationError),
    #[error("no models are configured on the proxy")]
    NoRouter,
    #[error(
        "Default Model not on proxy. Configure via `/model/new` or config.yaml. Default_model={model}, proxy_model_names={names:?}"
    )]
    UnknownDefaultModel { model: String, names: Vec<String> },
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error("the customer budget could not be created: {0}")]
    BudgetCreate(#[source] StoreError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Cache(#[from] CacheEvictionError),
    #[error("Customer already exists, passed user_id={user_id}. Please pass a new user_id.")]
    Duplicate { user_id: String },
    #[error("the request could not be encoded")]
    Encoding(#[source] serde_json::Error),
}
