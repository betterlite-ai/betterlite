use betterlite_auth::auth_key_lookup::jwt::JwtError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::projection::UserRecordError;

use crate::bulk_team_removal::error::BulkRemovalError;
use crate::key_archive::KeyArchiveError;
use crate::key_events::deleted::DeletedAuditError;
use crate::list_api::problem::ManagementProblem;

#[derive(Debug, thiserror::Error)]
pub enum UserBatchError {
    #[error(transparent)]
    Problem(#[from] ManagementProblem),
    #[error(transparent)]
    Removal(#[from] BulkRemovalError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    UserRecord(#[from] UserRecordError),
    #[error(transparent)]
    KeyRecord(#[from] TokenDecodeError),
    #[error(transparent)]
    Jwt(#[from] JwtError),
    #[error(transparent)]
    Archive(#[from] KeyArchiveError),
    #[error(transparent)]
    Invalidation(#[from] super::invalidation::InvalidationFailure),
    #[error("the deleted key audit record cannot be built: {0}")]
    KeyAudit(String),
    #[error("the bulk delete row cannot be encoded or read")]
    Encode(#[from] serde_json::Error),
    #[error("the stored row selected by the bulk delete is missing")]
    MissingRow,
}

impl UserBatchError {
    // _error_message: the detail of a ManagementProblem, the exception text otherwise
    #[must_use]
    pub fn failure(self) -> BatchFailure {
        match self {
            Self::Problem(problem) | Self::Removal(BulkRemovalError::Problem(problem)) => {
                BatchFailure::Problem(problem)
            }
            other @ Self::Removal(_)
            | other @ Self::Database(_)
            | other @ Self::UserRecord(_)
            | other @ Self::KeyRecord(_)
            | other @ Self::Jwt(_)
            | other @ Self::Archive(_)
            | other @ Self::Invalidation(_)
            | other @ Self::KeyAudit(_)
            | other @ Self::Encode(_)
            | other @ Self::MissingRow => BatchFailure::Message(other.to_string()),
        }
    }
}

impl From<DeletedAuditError> for UserBatchError {
    fn from(source: DeletedAuditError) -> Self {
        Self::KeyAudit(source.to_string())
    }
}

// the exception a rolled-back transaction reports once per row
#[derive(Debug)]
pub enum BatchFailure {
    Problem(ManagementProblem),
    Message(String),
}

impl BatchFailure {
    #[must_use]
    pub fn error_message(&self) -> String {
        match self {
            Self::Problem(problem) => problem.0.detail.clone(),
            Self::Message(text) => text.clone(),
        }
    }
}
