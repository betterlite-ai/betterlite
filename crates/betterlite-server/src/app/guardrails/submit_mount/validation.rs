use axum::Json;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::{Deserialize, Serialize};

use crate::error_handlers::request::{LocationPart, ValidationIssue};

// A rejected register body is at most axum's two MiB, echoed once inside its issue.
const MAX_ISSUE_BYTES: usize = 0x0040_0000;

// LiteLLM's validation handler keeps type, loc and msg, so the echoed input never leaves with its api_key
#[derive(Deserialize, Serialize)]
struct Issues {
    detail: Vec<ValidationIssue>,
}

pub(super) async fn without_input(response: Response) -> Response {
    if response.status() != StatusCode::UNPROCESSABLE_ENTITY {
        return response;
    }
    let issues = match to_bytes(response.into_body(), MAX_ISSUE_BYTES).await {
        Ok(bytes) => serde_json::from_slice::<Issues>(&bytes),
        Err(error) => {
            tracing::error!(%error, "the guardrail validation error could not be read");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let mut public = match issues {
        Ok(public) => public,
        Err(error) => {
            tracing::error!(%error, "the guardrail validation error is not an issue list");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let name = LocationPart::Field("guardrail_name".to_owned());
    // pydantic types guardrail_name as str, so serde's message for a non-text name becomes its string_type issue
    for issue in &mut public.detail {
        if issue.error_type == "value_error" && issue.loc.last() == Some(&name) {
            "string_type".clone_into(&mut issue.error_type);
            "Input should be a valid string".clone_into(&mut issue.msg);
        }
    }
    (StatusCode::UNPROCESSABLE_ENTITY, Json(public)).into_response()
}
