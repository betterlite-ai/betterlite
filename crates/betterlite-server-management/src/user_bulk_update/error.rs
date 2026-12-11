use crate::password_policy::error::PasswordError;
use crate::user_update::error::UserUpdateError;
use betterlite_db::postgres_store::errors::DbError;
use std::num::TryFromIntError;

#[derive(Debug, thiserror::Error)]
pub enum BulkError {
    #[error("{0}")]
    Database(#[from] DbError),
    #[error("{0}")]
    Driver(#[from] tokio_postgres::Error),
    #[error("{message}")]
    HttpError { status: u16, message: String },
    #[error("{0}")]
    Forbidden(&'static str),
    #[error("'UpdateUserRequestNoUserIDorEmail' object has no attribute 'user_email'")]
    MissingEmail,
    #[error("direct JSON update requires a serialized value for {field}")]
    DirectJson { field: &'static str },
    #[error("the update response is not a mapping")]
    ResponseShape,
    #[error("{0}")]
    User(#[source] UserUpdateError),
    #[error("{0}")]
    Password(#[from] PasswordError),
    #[error("the bulk update payload cannot be serialized")]
    Json(#[from] serde_json::Error),
    #[error("the user count cannot be represented")]
    Count(#[from] TryFromIntError),
}

impl BulkError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Forbidden(_) => 403,
            Self::HttpError { status, .. } | Self::User(UserUpdateError::Http { status, .. }) => {
                *status
            }
            Self::Password(_) => 400,
            Self::Database(_)
            | Self::Driver(_)
            | Self::User(_)
            | Self::Json(_)
            | Self::Count(_)
            | Self::MissingEmail
            | Self::DirectJson { .. }
            | Self::ResponseShape => 500,
        }
    }
}

impl From<UserUpdateError> for BulkError {
    fn from(error: UserUpdateError) -> Self {
        if let UserUpdateError::Guard(guard) = &error
            && let Some(status) = guard.status_code()
        {
            return Self::HttpError {
                status: status.as_u16(),
                message: guard.to_string(),
            };
        }
        Self::User(error)
    }
}
