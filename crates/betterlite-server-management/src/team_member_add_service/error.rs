use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use thiserror::Error;

use crate::member_identity::error::MemberIdentityError;

// _add_team_members_to_team's failures: its two 404s and the database, roster and member errors it wraps.
#[derive(Debug, Error)]
pub enum MemberAddError {
    #[error("Team={team_id} was deleted while this member add was running")]
    TeamDeleted { team_id: String },
    #[error("the database statement failed")]
    Database(#[source] Box<DbError>),
    #[error(transparent)]
    Roster(#[from] TeamQueryError),
    #[error("the team roster could not be serialized")]
    Payload(#[source] serde_json::Error),
    #[error(transparent)]
    Member(#[from] MemberIdentityError),
    #[error("the team member add transaction did not finish within {seconds} seconds")]
    Timeout { seconds: u64 },
}

impl From<DbError> for MemberAddError {
    fn from(source: DbError) -> Self {
        Self::Database(Box::new(source))
    }
}

impl MemberAddError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::TeamDeleted { .. } => 404,
            Self::Member(error) => error.status(),
            Self::Database(_) | Self::Roster(_) | Self::Payload(_) | Self::Timeout { .. } => 500,
        }
    }
}
