use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_logging::logging_metadata::exception::{ExceptionFacts, failure_facts};
use betterlite_server_management::user_delete::error::{
    FailureStatus, UserDeleteError, UserDeleteRejection,
};
use serde::Serialize;

use crate::error_body::json_error;

mod tests;

#[derive(Serialize)]
struct DetailBody {
    detail: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

pub(super) fn respond_error(error: &UserDeleteError) -> Response {
    if let UserDeleteError::Rejection(rejection) = error {
        return rejection_response(rejection);
    }
    tracing::error!(error = %error, "the user delete failed");
    internal_error()
}

pub(super) fn rejection_response(rejection: &UserDeleteRejection) -> Response {
    (
        status_code(rejection.status()),
        Json(DetailBody {
            detail: ErrorDetail {
                error: rejection.to_string(),
            },
        }),
    )
        .into_response()
}

pub(super) fn internal_error() -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal Server Error",
        "internal_server_error",
        "500",
    )
}

pub(super) fn facts(error: &UserDeleteError) -> ExceptionFacts {
    if let UserDeleteError::Rejection(rejection) = error {
        return failure_facts(
            "HTTPException",
            error.to_string(),
            Some(status_code(rejection.status()).as_u16()),
        );
    }
    failure_facts("InternalServerError", error.to_string(), Some(500))
}

const fn status_code(status: FailureStatus) -> StatusCode {
    match status {
        FailureStatus::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        FailureStatus::BadRequest => StatusCode::BAD_REQUEST,
        FailureStatus::Forbidden => StatusCode::FORBIDDEN,
        FailureStatus::NotFound => StatusCode::NOT_FOUND,
    }
}
