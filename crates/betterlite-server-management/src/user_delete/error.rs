use betterlite_auth::auth_key_lookup::jwt::JwtError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::user_repository::projection::UserRecordError;
use betterlite_server_base::audit_events::record::AuditRecordError;

use crate::bulk_team_removal::error::BulkRemovalError;
use crate::key_events::deleted::DeletedAuditError;
use crate::user_bulk_delete::invalidation::InvalidationFailure;
use crate::user_delete::audit::UserAuditError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStatus {
    Internal,
    BadRequest,
    Forbidden,
    NotFound,
}

// delete_user's HTTPException details: every rejection FastAPI turns into a JSON detail body
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserDeleteRejection {
    #[error("No db connected")]
    NoDatabase,
    #[error("No user id passed in")]
    NoUserIds,
    #[error("Only PROXY_ADMIN or ORG_ADMIN users may delete users.")]
    OnlyAdmins,
    #[error("User not found, passed user_id={user_id}")]
    UserNotFound { user_id: String },
    #[error(
        "User {user_id} is not within your admin scope. Only PROXY_ADMIN may delete users outside your administered organizations."
    )]
    OutsideScope { user_id: String },
}

impl UserDeleteRejection {
    #[must_use]
    pub const fn status(&self) -> FailureStatus {
        match self {
            Self::NoDatabase => FailureStatus::Internal,
            Self::NoUserIds => FailureStatus::BadRequest,
            Self::OnlyAdmins | Self::OutsideScope { .. } => FailureStatus::Forbidden,
            Self::UserNotFound { .. } => FailureStatus::NotFound,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UserKeyAuditError {
    #[error("the key row cannot be encoded")]
    Row(#[source] serde_json::Error),
    #[error("the key audit record cannot be built")]
    Audit(#[source] AuditRecordError),
}

impl From<DeletedAuditError> for UserKeyAuditError {
    fn from(error: DeletedAuditError) -> Self {
        match error {
            DeletedAuditError::Row(source) => Self::Row(source),
            DeletedAuditError::Audit(record) => Self::Audit(record),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UserDeleteError {
    #[error(transparent)]
    Rejection(#[from] UserDeleteRejection),
    #[error("the caller's key cannot be encoded")]
    Caller(#[from] BulkRemovalError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    UserRecord(#[from] UserRecordError),
    #[error(transparent)]
    KeyRecord(#[from] TokenDecodeError),
    #[error(transparent)]
    TeamRecord(#[from] TeamRecordError),
    #[error("the user delete row cannot be encoded or read")]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Jwt(#[from] JwtError),
    #[error("the deleted user audit cannot be built")]
    Audit(#[from] UserAuditError),
    #[error(transparent)]
    KeyAudit(#[from] UserKeyAuditError),
    #[error("the user delete cache invalidation failed")]
    Invalidation(#[from] InvalidationFailure),
}
