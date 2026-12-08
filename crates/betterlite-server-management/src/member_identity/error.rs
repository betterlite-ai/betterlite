use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_server_base::team_access::error::TeamAccessError;
use thiserror::Error;

use crate::member_row_write::error::MemberRowWriteError;

// The failures LiteLLM's member identity helpers raise: its three 400 details, its 403 and its 500.
#[derive(Debug, Error)]
pub enum MemberIdentityError {
    #[error("Either user_id or user_email must be provided")]
    MissingIdentity,
    #[error("Multiple users found with email '{email}'. Please use 'user_id' instead.")]
    MultipleUsers { email: String },
    #[error("user_email '{email}' and user_id '{user_id}' do not belong to the same user.")]
    IdentityMismatch { email: String, user_id: String },
    #[error("{detail}")]
    ProvisioningForbidden { detail: String },
    #[error("Unable to add user - {identity}, to team - {team_id}, for reason - {source}")]
    AddMember {
        identity: String,
        team_id: String,
        #[source]
        source: Box<MemberRowWriteError>,
    },
    #[error("the caller could not be read")]
    Caller(#[from] TeamAccessError),
    #[error("the database connection could not be opened")]
    Store(#[source] Box<DbError>),
    #[error("the user row could not be read")]
    UserQuery(#[source] Box<DbError<RowDecodeError>>),
    #[error("the user row could not be read")]
    UserRead(#[source] Box<MemberRowWriteError>),
}

impl MemberIdentityError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::MissingIdentity | Self::MultipleUsers { .. } | Self::IdentityMismatch { .. } => {
                400
            }
            Self::ProvisioningForbidden { .. } => 403,
            Self::AddMember { .. }
            | Self::Caller(_)
            | Self::Store(_)
            | Self::UserQuery(_)
            | Self::UserRead(_) => 500,
        }
    }
}
