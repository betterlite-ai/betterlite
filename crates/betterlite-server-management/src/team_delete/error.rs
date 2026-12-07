use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_key_lookup::jwt::JwtError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::user_repository::RowDecodeError;

use crate::access_group_sync::team::TeamSyncError;
use crate::bulk_team_removal::error::BulkRemovalError;
use crate::key_archive::KeyArchiveError;
use crate::key_events::deleted::DeletedAuditError;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use betterlite_server_base::audit_events::record::AuditRecordError;
use betterlite_server_base::team_access::error::TeamAccessError;

// the HTTP status a rejection carries; the route maps it onto its own status type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStatus {
    Internal,
    BadRequest,
    Forbidden,
    NotFound,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TeamDeleteRejection {
    #[error("No db connected")]
    NoDatabase,
    #[error("No team id passed in")]
    MissingTeamIds,
    #[error("Team not found, passed team_id={team_id}")]
    TeamNotFound { team_id: String },
    #[error("You do not have access to this team")]
    Forbidden,
}

impl TeamDeleteRejection {
    #[must_use]
    pub const fn status(&self) -> FailureStatus {
        match self {
            Self::NoDatabase => FailureStatus::Internal,
            Self::MissingTeamIds => FailureStatus::BadRequest,
            Self::TeamNotFound { .. } => FailureStatus::NotFound,
            Self::Forbidden => FailureStatus::Forbidden,
        }
    }
}

// B784's hook error is crate-private, so the endpoint keeps the two public causes it can name
#[derive(Debug, thiserror::Error)]
pub enum TeamKeyAuditError {
    #[error("the key row cannot be encoded")]
    Row(#[source] serde_json::Error),
    #[error("the key audit record cannot be built")]
    Audit(#[source] AuditRecordError),
}

impl From<DeletedAuditError> for TeamKeyAuditError {
    fn from(source: DeletedAuditError) -> Self {
        match source {
            DeletedAuditError::Row(source) => Self::Row(source),
            DeletedAuditError::Audit(source) => Self::Audit(source),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TeamDeleteError {
    #[error(transparent)]
    Rejection(#[from] TeamDeleteRejection),
    #[error("the caller's key cannot be encoded")]
    Caller(#[source] BulkRemovalError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Query(#[from] TeamQueryError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the email lookup for deleted team members failed")]
    UserLookup(#[source] DbError<RowDecodeError>),
    #[error(transparent)]
    KeyRecord(#[from] TokenDecodeError),
    #[error(transparent)]
    Jwt(#[from] JwtError),
    #[error(transparent)]
    KeyArchive(#[from] KeyArchiveError),
    #[error(transparent)]
    KeyAudit(#[from] TeamKeyAuditError),
    #[error(transparent)]
    Models(#[from] ModelTeamAssignmentError),
    #[error(transparent)]
    Sync(#[from] TeamSyncError),
    #[error("the team delete cache invalidation failed")]
    Invalidation(#[from] InvalidationError),
    #[error("the team delete row cannot be encoded or read")]
    Encode(#[from] serde_json::Error),
    #[error("the team delete transaction did not finish within {seconds} seconds")]
    Timeout { seconds: u64 },
}
