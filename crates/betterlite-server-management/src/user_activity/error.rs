use betterlite_analytics::canonical_date::{PublicFailure, raise_public};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::user_activity_scope::error::UserActivityScopeError;

#[derive(Debug, thiserror::Error)]
pub enum UserActivityError {
    #[error("{}", CommonProxyErrors::DbNotConnectedError.as_str())]
    DatabaseNotConnected,
    #[error("Please provide start_date and end_date")]
    MissingDates,
    #[error("{error}")]
    Public { status_code: u16, error: String },
    #[error(transparent)]
    Caller(#[from] ManagementGuardError),
    #[error("Failed to fetch analytics: {message}")]
    Analytics { message: String },
    #[error("{message}")]
    Internal { message: String },
}

impl UserActivityError {
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::DatabaseNotConnected | Self::Analytics { .. } | Self::Internal { .. } => 500,
            Self::MissingDates => 400,
            Self::Public { status_code, .. } => *status_code,
            Self::Caller(error) => match error.status_code() {
                Some(status) => status.as_u16(),
                None => 500,
            },
        }
    }

    #[must_use]
    pub fn detail(&self) -> String {
        self.to_string()
    }
}

pub fn scope_failure(error: UserActivityScopeError) -> UserActivityError {
    match error {
        UserActivityScopeError::Caller(caller) => UserActivityError::Caller(caller),
        UserActivityScopeError::Denied(denied) => {
            let public = raise_public(PublicFailure::ScopeDenied(denied));
            UserActivityError::Public {
                status_code: public.status_code,
                error: public.detail.error,
            }
        }
    }
}
