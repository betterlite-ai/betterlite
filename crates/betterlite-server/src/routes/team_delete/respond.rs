use crate::error_body::json_error;
use crate::error_handlers::request::failure_facts;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::team_delete::error::{
    FailureStatus, TeamDeleteError, TeamDeleteRejection,
};
use serde::Serialize;
#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}
#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}
pub(super) fn respond_error(error: &TeamDeleteError) -> Response {
    let TeamDeleteError::Rejection(rejection) = error else {
        tracing::error!(error = %error, "the team delete failed");
        return internal_error();
    };
    rejection_response(rejection)
}
pub(super) fn rejection_response(rejection: &TeamDeleteRejection) -> Response {
    if matches!(rejection, TeamDeleteRejection::Forbidden) {
        return (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: rejection.to_string(),
            }),
        )
            .into_response();
    }
    error_detail(status_code(rejection.status()), &rejection.to_string())
}
fn error_detail(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(DetailBody {
            detail: ErrorDetail {
                error: message.to_owned(),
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
pub(super) fn facts(error: &TeamDeleteError) -> ExceptionFacts {
    let TeamDeleteError::Rejection(rejection) = error else {
        return failure_facts("InternalServerError", error.to_string(), Some(500));
    };
    let status = status_code(rejection.status());
    failure_facts("HTTPException", error.to_string(), Some(status))
}
const fn status_code(status: FailureStatus) -> u16 {
    match status {
        FailureStatus::Internal => 500,
        FailureStatus::BadRequest => 400,
        FailureStatus::Forbidden => 403,
        FailureStatus::NotFound => 404,
    }
}
