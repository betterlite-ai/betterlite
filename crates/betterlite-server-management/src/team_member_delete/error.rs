use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_key_lookup::jwt::JwtError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::user_repository::projection::UserRecordError;
use betterlite_logging::private_json::error::PrivateJsonError;

use crate::bulk_team_removal::error::BulkRemovalError;
use crate::key_archive::KeyArchiveError;
use betterlite_server_base::audit_events::record::AuditRecordError;
use betterlite_server_base::team_access::error::TeamAccessError;

// the HTTP status a rejection carries; the route maps it onto its own status type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureStatus {
    Internal,
    BadRequest,
    Forbidden,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemberDeleteRejection {
    #[error("No db connected")]
    NoDatabase,
    #[error("No team id passed in")]
    MissingTeamId,
    #[error("Either user_id or user_email needs to be passed in")]
    MissingIdentity,
    #[error("Team id={0} does not exist in db")]
    UnknownTeam(String),
    #[error("User not found in team")]
    UserNotInTeam,
    #[error(
        "Call not allowed. User not proxy admin OR team admin. route={route}, team_id={team_id}"
    )]
    Forbidden {
        route: &'static str,
        team_id: String,
    },
}

impl MemberDeleteRejection {
    #[must_use]
    pub const fn status(&self) -> FailureStatus {
        match self {
            Self::NoDatabase => FailureStatus::Internal,
            Self::MissingTeamId
            | Self::MissingIdentity
            | Self::UnknownTeam(_)
            | Self::UserNotInTeam => FailureStatus::BadRequest,
            Self::Forbidden { .. } => FailureStatus::Forbidden,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum MemberDeleteError {
    #[error(transparent)]
    Rejection(#[from] MemberDeleteRejection),
    #[error("the caller's key cannot be encoded")]
    Caller(#[source] BulkRemovalError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Team(#[from] TeamQueryError),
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
    Audit(#[from] AuditRecordError),
    #[error(transparent)]
    Membership(#[from] PrivateJsonError),
    #[error("the team member delete row cannot be encoded or read")]
    Encode(#[from] serde_json::Error),
    #[error("the team member cache invalidation failed")]
    Invalidation(#[from] InvalidationError),
    #[error("the stored row selected by the team member delete is missing")]
    MissingRow,
    #[error("the team member delete transaction did not finish within {seconds} seconds")]
    Timeout { seconds: u64 },
}
