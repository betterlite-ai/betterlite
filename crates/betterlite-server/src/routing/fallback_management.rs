use crate::tracing_routes::router::{ValidationBody, ValidationIssue};
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_server_ops::fallback_management::Kind;
use serde::Deserialize;
use serde_with::{As, DefaultOnNull};
use std::collections::BTreeSet;
mod tests;
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub model: String,
    pub fallback_models: Vec<String>,
    #[serde(default, deserialize_with = "As::<DefaultOnNull>::deserialize")]
    pub fallback_type: Kind,
}
#[derive(Debug, thiserror::Error)]
pub enum Invalid {
    #[error("body exceeds 1048576 bytes")]
    TooLarge,
    #[error("body: {0}")]
    Body(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("invalid body")]
    Trailing(#[from] serde_json::Error),
    #[error("{0}: {2}")]
    Field(&'static str, &'static str, &'static str),
    #[error("invalid fallback_type")]
    Query,
}
pub fn parse(body: &[u8]) -> Result<Create, Invalid> {
    if body.len() > 0x0010_0000 {
        return Err(Invalid::TooLarge);
    }
    let mut json = serde_json::Deserializer::from_slice(body);
    let request: Create = serde_path_to_error::deserialize(&mut json)?;
    json.end()?;
    let model = request.model.trim().to_owned();
    if model.is_empty() {
        let msg = "Value error, model must be a non-empty string";
        return Err(Invalid::Field("model", "value_error", msg));
    }
    let targets = &request.fallback_models;
    if targets.is_empty() {
        let msg = "List should have at least 1 item after validation, not 0";
        return Err(Invalid::Field("fallback_models", "too_short", msg));
    }
    let mut seen = BTreeSet::new();
    if targets.iter().any(|name| !seen.insert(name)) {
        let msg = "Value error, fallback_models must not contain duplicates";
        return Err(Invalid::Field("fallback_models", "value_error", msg));
    }
    Ok(Create { model, ..request })
}
impl IntoResponse for Invalid {
    fn into_response(self) -> Response {
        let literal = "Input should be 'general', 'context_window' or 'content_policy'";
        let (location, field, kind, msg) = match self {
            Self::TooLarge => ("body", "body", "too_long", "body exceeds 1048576 bytes"),
            Self::Body(error) => match error.path().to_string().as_str() {
                "fallback_type" => ("body", "fallback_type", "literal_error", literal),
                "model" => ("body", "model", "string_type", "Expected string"),
                "fallback_models" => ("body", "fallback_models", "list_type", "Expected list"),
                _ => ("body", "body", "json_invalid", "JSON decode error"),
            },
            Self::Trailing(_) => ("body", "body", "json_invalid", "JSON decode error"),
            Self::Field(name, code, message) => ("body", name, code, message),
            Self::Query => ("query", "fallback_type", "literal_error", literal),
        };
        let loc = vec![location.to_owned(), field.to_owned()];
        let detail = vec![ValidationIssue { kind, loc, msg }];
        let body = Json(ValidationBody { detail });
        (StatusCode::UNPROCESSABLE_ENTITY, body).into_response()
    }
}
