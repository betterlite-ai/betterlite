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
    message: String,
    r#type: &'static str,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn error(error: &BulkError) -> Response {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match error {
        BulkError::Forbidden(message) => {
            (status, Json(ErrorBody { detail: message })).into_response()
        }
        BulkError::HttpError { message, .. } => (
            status,
            Json(ErrorBody {
                detail: Detail {
                    error: message.clone(),
                },
            }),
        )
            .into_response(),
        BulkError::MissingEmail => (
            status,
            Json(ErrorBody {
                detail: Detail {
                    error: error.to_string(),
                },
            }),
        )
            .into_response(),
        BulkError::User(UserUpdateError::Http {
            status: code,
            detail,
        }) => {
            let http_status =
                StatusCode::from_u16(*code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            match detail {
                UpdateDetail::Text(text) => {
                    (http_status, Json(ErrorBody { detail: text })).into_response()
                }
                UpdateDetail::Error(text) => (
                    http_status,
                    Json(ErrorBody {
                        detail: Detail {
                            error: text.clone(),
                        },
                    }),
                )
                    .into_response(),
            }
        }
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
                    message: error.to_string(),
                    r#type: "internal_server_error",
                },
            }),
        )
            .into_response(),
    }
}

mod tests;
