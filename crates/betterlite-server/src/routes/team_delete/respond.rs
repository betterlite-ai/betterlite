use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::team_delete::error::{
    FailureStatus, TeamDeleteError, TeamDeleteRejection,
};
use serde::Serialize;

use crate::error_body::json_error;
use crate::error_handlers::request::failure_facts;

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
    match rejection {
        TeamDeleteRejection::NoDatabase => {
            error_detail(StatusCode::INTERNAL_SERVER_ERROR, "No db connected")
        }
        TeamDeleteRejection::MissingTeamIds => {
            error_detail(StatusCode::BAD_REQUEST, "No team id passed in")
        }
        TeamDeleteRejection::TeamNotFound { team_id } => error_detail(
            StatusCode::NOT_FOUND,
            &format!("Team not found, passed team_id={team_id}"),
        ),
        // team_access_denied raises a plain string detail, not the error object the other two use
        TeamDeleteRejection::Forbidden => (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: rejection.to_string(),
            }),
        )
            .into_response(),
    }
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
    let (class_name, status) = match error {
        TeamDeleteError::Rejection(rejection) => ("HTTPException", status_code(rejection.status())),
        TeamDeleteError::Caller(_)
        | TeamDeleteError::Access(_)
        | TeamDeleteError::Query(_)
        | TeamDeleteError::Database(_)
        | TeamDeleteError::UserLookup(_)
        | TeamDeleteError::KeyRecord(_)
        | TeamDeleteError::Jwt(_)
        | TeamDeleteError::KeyArchive(_)
        | TeamDeleteError::KeyAudit(_)
        | TeamDeleteError::Models(_)
        | TeamDeleteError::Sync(_)
        | TeamDeleteError::Invalidation(_)
        | TeamDeleteError::Encode(_)
        | TeamDeleteError::Timeout { .. } => ("InternalServerError", 500),
    };
    failure_facts(class_name, error.to_string(), Some(status))
}

const fn status_code(status: FailureStatus) -> u16 {
    match status {
        FailureStatus::Internal => 500,
        FailureStatus::BadRequest => 400,
        FailureStatus::Forbidden => 403,
        FailureStatus::NotFound => 404,
    }
}
