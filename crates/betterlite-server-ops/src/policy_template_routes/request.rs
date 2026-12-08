use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_openai::openai_base_config::Object;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use betterlite_server_base::json_body::BodyError;
use betterlite_server_base::json_body::decode_body;

// LiteLLM's EnrichTemplateRequest: competitors carries pydantic's max_length, checked after decoding
#[derive(Clone, Debug, Deserialize)]
pub struct EnrichTemplateRequest {
    pub template_id: String,
    pub parameters: Object,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub competitors: Option<Vec<String>>,
    #[serde(default)]
    pub instruction: Option<String>,
}

#[derive(Debug, Error)]
pub enum EnrichRequestError {
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("competitors list exceeds maximum of {maximum}")]
    TooLong { maximum: usize, length: usize },
}

pub fn decode_enrich_request(
    bytes: &[u8],
    max_competitors: usize,
) -> Result<EnrichTemplateRequest, EnrichRequestError> {
    let request: EnrichTemplateRequest = decode_body(bytes)?;
    if let Some(competitors) = &request.competitors
        && competitors.len() > max_competitors
    {
        return Err(EnrichRequestError::TooLong {
            maximum: max_competitors,
            length: competitors.len(),
        });
    }
    Ok(request)
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: String,
}

impl IntoResponse for EnrichRequestError {
    fn into_response(self) -> Response {
        match self {
            Self::Body(error) => error.into_response(),
            Self::TooLong { maximum, length } => {
                let issue = ValidationIssue {
                    kind: "too_long",
                    loc: ["body", "competitors"],
                    msg: format!(
                        "List should have at most {maximum} items after validation, not {length}"
                    ),
                };
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(ValidationBody { detail: [issue] }),
                )
                    .into_response()
            }
        }
    }
}
