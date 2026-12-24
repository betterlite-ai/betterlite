use axum::Json;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

// A rejected register body is at most axum's two MiB, echoed once inside its issue.
const MAX_ISSUE_BYTES: usize = 0x0040_0000;

#[derive(Deserialize, Serialize)]
struct Issues {
    detail: Vec<Issue>,
}

// LiteLLM's validation handler keeps type, loc and msg, so the echoed input never leaves with its api_key
#[derive(Deserialize, Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: String,
    loc: Box<RawValue>,
    msg: String,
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
    match issues {
        Ok(public) => (StatusCode::UNPROCESSABLE_ENTITY, Json(public)).into_response(),
        Err(error) => {
            tracing::error!(%error, "the guardrail validation error is not an issue list");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
