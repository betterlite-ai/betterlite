use std::fmt::Display;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;

pub(super) const MISSING_DATES: &str = "Please provide start_date and end_date";
pub(super) const NO_DB_CONNECTED: &str = "No db connected";

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

// otel_unhandled_exception_handler renders an uncaught error as this one internal error body
pub(super) fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalMessage {
                message: "Internal server error",
                kind: "internal_server_error",
            },
        }),
    )
        .into_response()
}

pub(super) fn caught_failure(error: &dyn Display) -> Response {
    tracing::warn!(error = %error, "a spend diagnostics read failed");
    internal_error()
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
}

// FastAPI rejects the missing required model_group query parameter before the handler runs
pub(super) fn missing_model_group() -> Response {
    let body = ValidationBody {
        detail: [ValidationIssue {
            kind: "missing",
            loc: ["query", "model_group"],
            msg: "Field required",
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

// the ProxyException raised before the try block keeps its own type and param, and its code renders as text
pub(super) fn prisma_not_initialized() -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: "Prisma Client is not initialized".to_owned(),
            error_type: WireField::Text("internal_error".to_owned()),
            param: WireField::Text("None".to_owned()),
            code: WireField::Text(StatusCode::UNAUTHORIZED.as_u16().to_string()),
        },
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}
