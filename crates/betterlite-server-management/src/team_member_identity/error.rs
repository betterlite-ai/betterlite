use axum::http::StatusCode;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_server_base::team_access::error::TeamAccessError;
use thiserror::Error;

use crate::team_callback_policy::error::{ErrorDetail, HttpFailure};
use crate::team_member_add_service::error::MemberAddError;

// the failures of team_call_validation_checks, team_member_add_duplication_check, the permission step and the role rewrite
#[derive(Debug, Error)]
pub enum TeamMemberIdentityError {
    #[error("No db connected")]
    NoDbConnected,
    #[error("No team id passed in")]
    MissingTeamId,
    #[error("No member/members passed in")]
    MissingMember,
    #[error(transparent)]
    AlreadyInTeam(Box<ProxyException>),
    #[error(
        "Call not allowed. User not proxy admin OR team admin. route=/team/member_add, team_id={team_id}"
    )]
    NotAllowed { team_id: String },
    #[error(
        "Available-team self-join cannot set per-member budget or model controls (max_budget_in_team, budget_duration, allowed_models); these are admin-only."
    )]
    SelfJoinControls,
    #[error(
        "Available-team self-join cannot assign 'admin' role. Only proxy/team/org admins can add admins to a team."
    )]
    SelfJoinAdmin,
    #[error(
        "Available-team self-join can only add the caller (user_id must match the authenticated user's user_id)."
    )]
    SelfJoinIdentity,
    #[error("Team id={team_id} does not exist in db")]
    TeamMissing { team_id: String },
    #[error("User {user_id} is not a member of team {team_id}")]
    MemberMissing { team_id: String, user_id: String },
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error("the database statement failed")]
    Database(#[source] Box<DbError>),
    #[error(transparent)]
    Roster(#[from] TeamQueryError),
    #[error(transparent)]
    RosterWrite(#[from] MemberAddError),
    #[error("the audit value cannot be encoded")]
    Payload(#[source] serde_json::Error),
    #[error("the audit value cannot be encoded")]
    Audit(#[source] PrivateJsonError),
}

impl From<DbError> for TeamMemberIdentityError {
    fn from(source: DbError) -> Self {
        Self::Database(Box::new(source))
    }
}

impl TeamMemberIdentityError {
    // the HTTPException's status and detail; a ProxyException and the internal causes carry neither
    #[must_use]
    pub fn failure(&self) -> Option<HttpFailure> {
        let detail = ErrorDetail::Error {
            error: self.to_string(),
        };
        match self {
            Self::NoDbConnected => Some(HttpFailure {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail,
            }),
            Self::MissingTeamId | Self::MissingMember => Some(HttpFailure {
                status: StatusCode::BAD_REQUEST,
                detail,
            }),
            Self::NotAllowed { .. }
            | Self::SelfJoinControls
            | Self::SelfJoinAdmin
            | Self::SelfJoinIdentity => Some(HttpFailure {
                status: StatusCode::FORBIDDEN,
                detail,
            }),
            Self::TeamMissing { .. } | Self::MemberMissing { .. } => Some(HttpFailure {
                status: StatusCode::NOT_FOUND,
                detail,
            }),
            Self::AlreadyInTeam(_)
            | Self::Access(_)
            | Self::Database(_)
            | Self::Roster(_)
            | Self::RosterWrite(_)
            | Self::Payload(_)
            | Self::Audit(_) => None,
        }
    }

    #[must_use]
    pub fn proxy_exception(&self) -> Option<&ProxyException> {
        match self {
            Self::AlreadyInTeam(exception) => Some(exception.as_ref()),
            Self::NoDbConnected
            | Self::MissingTeamId
            | Self::MissingMember
            | Self::NotAllowed { .. }
            | Self::SelfJoinControls
            | Self::SelfJoinAdmin
            | Self::SelfJoinIdentity
            | Self::TeamMissing { .. }
            | Self::MemberMissing { .. }
            | Self::Access(_)
            | Self::Database(_)
            | Self::Roster(_)
            | Self::RosterWrite(_)
            | Self::Payload(_)
            | Self::Audit(_) => None,
        }
    }
}
