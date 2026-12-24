use axum::Json;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::{Deserialize, Serialize};

// Leave room for the default two MiB extractor body plus the validation envelope.
const MAX_VALIDATION_BYTES: usize = 0x0040_0000;

// The write handlers include rejected input, which can contain credentials.
#[derive(Deserialize, Serialize)]
struct Validation {
    detail: Detail,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Detail {
    Issues(Vec<Issue>),
    Rejected(String),
}

#[derive(Deserialize, Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<String>,
    msg: String,
}

pub(super) async fn public_errors(response: Response) -> Response {
    let status = response.status();
    if status != StatusCode::UNPROCESSABLE_ENTITY {
        return response;
    }
    let Ok(bytes) = to_bytes(response.into_body(), MAX_VALIDATION_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut body) = serde_json::from_slice::<Validation>(&bytes) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Detail::Issues(issues) = &mut body.detail {
        for issue in issues {
            if issue.kind == "value_error"
                && issue
                    .loc
                    .last()
                    .is_some_and(|field| field == "guardrail_name")
            {
                "string_type".clone_into(&mut issue.kind);
                "Input should be a valid string".clone_into(&mut issue.msg);
            }
        }
    }
    (status, Json(body)).into_response()
}
