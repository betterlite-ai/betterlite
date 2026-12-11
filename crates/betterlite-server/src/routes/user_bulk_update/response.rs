use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::user_bulk_update::error::BulkError;
use betterlite_server_management::user_update::error::{UpdateDetail, UserUpdateError};
use serde::Serialize;

#[derive(Serialize)]
struct ErrorBody<T> {
    detail: T,
}
#[derive(Serialize)]
struct Detail {
    error: String,
}
#[derive(Serialize)]
struct Unexpected {
    error: UnexpectedDetail,
}
#[derive(Serialize)]
struct UnexpectedDetail {
    message: &'static str,
    r#type: &'static str,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn error(error: &BulkError) -> Response {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match error {
        BulkError::Forbidden(message) => {
            (status, Json(ErrorBody { detail: message })).into_response()
        }
        BulkError::HttpError { message, .. } => detail_error(status, message.clone()),
        BulkError::MissingEmail => detail_error(status, error.to_string()),
        BulkError::User(UserUpdateError::Http { detail, .. }) => match detail {
            UpdateDetail::Text(text) => (status, Json(ErrorBody { detail: text })).into_response(),
            UpdateDetail::Error(text) => detail_error(status, text.clone()),
        },
        BulkError::Database(_)
        | BulkError::Driver(_)
        | BulkError::DirectJson { .. }
        | BulkError::ResponseShape
        | BulkError::User(_)
        | BulkError::Password(_)
        | BulkError::Json(_)
        | BulkError::Count(_) => (
            status,
            Json(Unexpected {
                error: UnexpectedDetail {
                    message: "Internal server error",
                    r#type: "internal_server_error",
                },
            }),
        )
            .into_response(),
    }
}

#[cfg_attr(test, mutants::skip)]
fn detail_error(status: StatusCode, message: String) -> Response {
    (
        status,
        Json(ErrorBody {
            detail: Detail { error: message },
        }),
    )
        .into_response()
}

mod tests;
