use super::runner::Operation;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::server_payload::RequestError;
use betterlite_prompts::arguments::json::Json as Input;
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Detail<Text> {
    pub error: Text,
}
#[derive(Serialize)]
pub(super) struct Refusal<Text> {
    pub detail: Detail<Text>,
}
#[derive(Serialize)]
struct Validation {
    detail: [Issue; 1],
}
#[derive(Serialize)]
struct Issue {
    r#type: &'static str,
    loc: [&'static str; 1],
    msg: String,
    input: Input,
}

pub(super) fn validation_response(error: RequestError, input: Input) -> Response {
    let (kind, msg) = match error {
        RequestError::Value(message) => ("value_error", format!("Value error, {message}")),
        RequestError::Shape(source) => ("value_error", source.to_string()),
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(Validation {
            detail: [Issue {
                r#type: kind,
                loc: ["body"],
                msg,
                input,
            }],
        }),
    )
        .into_response()
}

pub(super) fn denied(operation: Operation) -> Response {
    let error = match operation {
        Operation::Connection => {
            "User does not have permission to test MCP server connections. Only PROXY_ADMIN users can perform this action."
        }
        Operation::Tools => {
            "User does not have permission to test MCP server tools. Only PROXY_ADMIN users can perform this action."
        }
    };
    (
        StatusCode::FORBIDDEN,
        Json(Refusal {
            detail: Detail { error },
        }),
    )
        .into_response()
}
