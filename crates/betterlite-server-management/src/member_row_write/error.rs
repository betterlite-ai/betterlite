use std::convert::Infallible;
use std::error::Error;

use betterlite_config::loader::ConfigError;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::user_repository::projection::UserRecordError;
use thiserror::Error;

pub const MULTIPLE_USERS: &str =
    "Multiple users with this email found in db. Please use 'user_id' instead.";
pub const MISSING_USER: &str = "Unable to update user table with membership information!";

#[derive(Debug, Error)]
pub enum MemberRowWriteError {
    #[error("{MULTIPLE_USERS}")]
    MultipleUsers,
    #[error("{MISSING_USER}")]
    MissingUser,
    #[error("the internal user defaults did not resolve")]
    Defaults(#[from] ConfigError),
    #[error("the user row could not be written")]
    UserWrite(#[from] KeyUserWriteError),
    #[error("the user row could not be read")]
    UserRead(#[from] TableOpsError<Infallible>),
    #[error("the user row could not be decoded")]
    UserRecord(#[from] UserRecordError),
    #[error("the database statement failed")]
    Query(#[from] DbError<Infallible>),
    #[error("the database returned no {field} row")]
    MissingRow { field: &'static str },
    #[error("the membership row could not be decoded")]
    Membership(#[source] serde_json::Error),
    #[error("the {field} field is not a user row column")]
    Column { field: String },
    #[error("the member budget could not be resolved")]
    Budget(#[source] Box<dyn Error + Send + Sync>),
}

impl MemberRowWriteError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::MultipleUsers => 400,
            Self::MissingUser
            | Self::Defaults(_)
            | Self::UserWrite(_)
            | Self::UserRead(_)
            | Self::UserRecord(_)
            | Self::Query(_)
            | Self::MissingRow { .. }
            | Self::Membership(_)
            | Self::Column { .. }
            | Self::Budget(_) => 500,
        }
    }
}
