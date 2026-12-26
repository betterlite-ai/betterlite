use betterlite_db::migration_ledger::lock::LockError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use betterlite_server_management::user_bulk_create::error::CreateError;
use betterlite_server_management::user_bulk_delete::error::UserBatchError;
use std::num::TryFromIntError;

use crate::key_persistence::error::KeyPersistenceError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CollaboratorError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Count(#[from] TryFromIntError),
    #[error(transparent)]
    User(#[from] DbError<RowDecodeError>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Team(#[from] TeamRecordError),
    #[error("a bulk user row disappeared")]
    MissingRow,
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Key(#[from] KeyPersistenceError),
    #[error("organization membership failed with status {status}")]
    Organization { status: u16 },
    #[error("key generation could not initialize its random source")]
    Random(#[from] LockError),
    #[error(transparent)]
    Timezone(#[from] TimezoneFailure),
}

// The directory the operator configured, kept beside jiff's failure so a request reports both.
#[derive(Debug, Clone, thiserror::Error)]
#[error("the TZDIR directory {directory} could not be loaded")]
pub(crate) struct TimezoneFailure {
    pub(crate) directory: String,
    #[source]
    pub(crate) source: jiff::Error,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BackendError {
    #[error(transparent)]
    Create(#[from] CreateError<CollaboratorError>),
    #[error(transparent)]
    Delete(#[from] UserBatchError),
    #[error(transparent)]
    Timezone(#[from] TimezoneFailure),
    #[error("the configured audit log callbacks cannot be delivered")]
    AuditCallbacks,
    #[error("the bulk user dependencies are unavailable")]
    Unavailable,
}
