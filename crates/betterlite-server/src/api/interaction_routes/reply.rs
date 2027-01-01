use axum::http::StatusCode;
use axum::response::Response;

use crate::error_body::json_error;

pub(super) fn reserved(field: &str) -> Response {
    let message = format!("{field} is reserved for interaction server configuration");
    json_error(
        StatusCode::BAD_REQUEST,
        &message,
        "invalid_request_error",
        "400",
    )
}
