use std::collections::BTreeMap;
use std::fmt;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::request_body_safety::SafetyError;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_prompts::dotprompt_templates::preview::PreviewError;
use thiserror::Error;
use tokio::sync::AcquireError;
use tokio::task::JoinError;

use super::decode::DecodeError;
use crate::auth::failures::body_too_large_response;
use crate::error_body::ModelError;
use crate::pre_call::failure::PreCallFailure;
use crate::request_form::validation_body;
use crate::routes::chat::prompt_execution::ExecutionError;

#[derive(Error)]
pub(super) enum ToolError {
    #[error("request body too large")]
    Size { observed: usize, limit: usize },
    #[error("could not read request body")]
    Read(#[source] axum::Error),
    #[error("{0}")]
    Decode(#[from] DecodeError),
    #[error("{0}")]
    Preview(#[from] PreviewError),
    #[error("the prompt contains prohibited request parameters")]
    Safety(#[from] SafetyError),
    #[error("prompt worker unavailable")]
    Capacity(#[from] AcquireError),
    #[error("prompt worker failed")]
    Worker(#[from] JoinError),
    #[error("{0}")]
    Execution(#[from] ExecutionError),
}

impl fmt::Debug for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl IntoResponse for ToolError {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Size { observed, limit } => return body_too_large_response(*observed, *limit),
            Self::Decode(error) => return decode_failure(error),
            Self::Preview(PreviewError::TemplateSize(_) | PreviewError::OutputSize(_)) => {
                return self.invalid(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "dotprompt_content",
                    "prompt_too_large",
                );
            }
            Self::Preview(PreviewError::Fuel(_)) => {
                return self.invalid(
                    StatusCode::BAD_REQUEST,
                    "dotprompt_content",
                    "prompt_render_limit",
                );
            }
            Self::Read(_)
            | Self::Safety(_)
            | Self::Preview(
                PreviewError::MissingModel
                | PreviewError::NoMessages
                | PreviewError::Frontmatter(_)
                | PreviewError::Metadata(_),
            ) => StatusCode::BAD_REQUEST,
            Self::Execution(error) => return self.execution_error(error),
            Self::Worker(_)
            | Self::Capacity(_)
            | Self::Preview(
                PreviewError::Encoding(_) | PreviewError::Render(_) | PreviewError::Fields(_),
            ) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ModelError::Detail(status, self.to_string()).into_response()
    }
}

fn decode_failure(error: &DecodeError) -> Response {
    let status = match error {
        DecodeError::Limit(ApiLimitError::JsonTooLarge { observed, limit }) => {
            return body_too_large_response(*observed, *limit);
        }
        DecodeError::MissingFile => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(validation_body(&["file"])),
            )
                .into_response();
        }
        DecodeError::Json { issue, .. } => {
            let body = BTreeMap::from([("detail", [issue])]);
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response();
        }

        DecodeError::Extension | DecodeError::Form(_) => StatusCode::BAD_REQUEST,
        DecodeError::Validation(_)
        | DecodeError::Limit(_)
        | DecodeError::Conversion(_)
        | DecodeError::Filename(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    ModelError::Detail(status, error.to_string()).into_response()
}

impl ToolError {
    fn execution_error(&self, error: &ExecutionError) -> Response {
        let mut status = StatusCode::INTERNAL_SERVER_ERROR;
        match error {
            ExecutionError::Parameter { name } => {
                return self.invalid(StatusCode::BAD_REQUEST, name, "400");
            }
            ExecutionError::Request { name, .. } => {
                return self.invalid(StatusCode::BAD_REQUEST, name, "400");
            }
            ExecutionError::PreCall(source) => {
                if let PreCallFailure::Http { status: code, .. } = &source.failure {
                    status = StatusCode::from_u16(*code).unwrap_or(status);
                }
            }
            ExecutionError::Calls(_)
            | ExecutionError::Envelope(_)
            | ExecutionError::Setup(_)
            | ExecutionError::Key(_)
            | ExecutionError::Encode(_)
            | ExecutionError::MissingId => {}
        }
        ModelError::Detail(status, self.to_string()).into_response()
    }

    fn invalid(&self, status: StatusCode, param: &str, code: &str) -> Response {
        let body = ErrorResponse {
            error: ErrorObject {
                message: self.to_string(),
                error_type: WireField::Text("invalid_request_error".to_owned()),
                param: WireField::Text(param.to_owned()),
                code: WireField::Text(code.to_owned()),
            },
        };
        (status, Json(body)).into_response()
    }
}
