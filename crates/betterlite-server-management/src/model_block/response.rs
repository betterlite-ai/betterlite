use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

use super::error::{BlockFailure, DB_NOT_CONNECTED};

#[derive(Serialize)]
struct ErrorDetail<'detail> {
    error: &'detail str,
}

#[derive(Serialize)]
struct DetailBody<'detail> {
    detail: ErrorDetail<'detail>,
}

// The updated row as FastAPI renders the endpoint's return annotation.
#[must_use]
pub fn success(row: JsonObject) -> Response {
    (StatusCode::OK, Json(row)).into_response()
}

// HTTPException's {"detail": {"error": ...}} for the no-database gate, and openai_exception_handler's
// {"error": exc.to_dict()} for every ProxyException the endpoint raises or the catch-all builds.
#[must_use]
pub fn failure(failure: BlockFailure) -> Response {
    match failure {
        BlockFailure::DatabaseNotConnected => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody {
                detail: ErrorDetail {
                    error: DB_NOT_CONNECTED,
                },
            }),
        )
            .into_response(),
        BlockFailure::Proxy(exception) => proxy_exception(&exception),
    }
}

fn proxy_exception(exception: &ProxyException) -> Response {
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|code| StatusCode::from_u16(code).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ErrorResponse {
        error: ErrorObject {
            message: exception.message.clone(),
            error_type: WireField::Text(exception.error_type.clone()),
            param: exception
                .param
                .clone()
                .map_or(WireField::Null, WireField::Text),
            code: WireField::Text(exception.code.clone()),
        },
    };
    (status, Json(body)).into_response()
}
