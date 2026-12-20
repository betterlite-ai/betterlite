use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use serde::Serialize;
use std::fmt::Display;

// the `{"detail": {"error": ...}}` envelope _daily_activity_error builds for both team activity routes
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TeamActivityError {
    #[error("User= {user_id} not found")]
    UserNotFound { user_id: String },
    #[error("User does not belong to Team= {team_id}. Call `/user/info` to see user's teams")]
    TeamMembership { team_id: String },
    #[error("{message}")]
    BadRequest { message: String },
    #[error("{message}")]
    Internal { message: String },
}

impl TeamActivityError {
    // get_team_daily_activity and get_team_spend_by_user raise this before any read
    #[must_use]
    pub fn database_not_connected() -> Self {
        Self::Internal {
            message: CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        }
    }

    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::UserNotFound { .. } | Self::TeamMembership { .. } => StatusCode::NOT_FOUND,
            Self::BadRequest { .. } => StatusCode::BAD_REQUEST,
            Self::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    #[must_use]
    pub fn internal<Error>(error: &Error) -> Self
    where
        Error: Display + ?Sized,
    {
        Self::Internal {
            message: error.to_string(),
        }
    }
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct ErrorBody {
    detail: ErrorDetail,
}

impl IntoResponse for TeamActivityError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = ErrorBody {
            detail: ErrorDetail {
                error: self.to_string(),
            },
        };
        (status, Json(body)).into_response()
    }
}
