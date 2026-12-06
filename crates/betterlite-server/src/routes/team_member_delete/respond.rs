use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::team_member_delete::error::{
    FailureStatus, MemberDeleteError, MemberDeleteRejection,
};
use serde::Serialize;

use crate::error_body::json_error;
use crate::error_handlers::request::failure_facts;

mod tests;

#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

pub(super) fn unprocessable(error: &MemberContractError) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: error.to_string(),
        }),
    )
        .into_response()
}

pub(super) fn respond_error(error: &MemberDeleteError) -> Response {
    let MemberDeleteError::Rejection(rejection) = error else {
        tracing::error!(error = %error, "the team member delete failed");
        return internal_error();
    };
    rejection_response(rejection)
}

pub(super) fn rejection_response(rejection: &MemberDeleteRejection) -> Response {
    let status = match rejection.status() {
        FailureStatus::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        FailureStatus::BadRequest => StatusCode::BAD_REQUEST,
        FailureStatus::Forbidden => StatusCode::FORBIDDEN,
    };
    (
        status,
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

pub(super) fn facts(error: &MemberDeleteError) -> ExceptionFacts {
    let (class_name, status) = match error {
        MemberDeleteError::Rejection(rejection) => {
            ("HTTPException", status_code(rejection.status()))
        }
        MemberDeleteError::Caller(_)
        | MemberDeleteError::Access(_)
        | MemberDeleteError::Team(_)
        | MemberDeleteError::Database(_)
        | MemberDeleteError::UserRecord(_)
        | MemberDeleteError::KeyRecord(_)
        | MemberDeleteError::Jwt(_)
        | MemberDeleteError::Archive(_)
        | MemberDeleteError::Audit(_)
        | MemberDeleteError::Membership(_)
        | MemberDeleteError::Encode(_)
        | MemberDeleteError::Invalidation(_)
        | MemberDeleteError::MissingRow
        | MemberDeleteError::Timeout { .. } => ("InternalServerError", 500),
    };
    failure_facts(class_name, error.to_string(), Some(status))
}

const fn status_code(status: FailureStatus) -> u16 {
    match status {
        FailureStatus::Internal => 500,
        FailureStatus::BadRequest => 400,
        FailureStatus::Forbidden => 403,
    }
}
