use axum::response::{IntoResponse, Response};
use axum::{Json, http::StatusCode};
use betterlite_server_management::ui_settings_routes::decode::{
    PatchBodyError, decode_ui_settings_patch,
};
use betterlite_server_ops::fallback_management::Kind;
use betterlite_server_spend::cost_settings_routes::decode::{
    LocPart::{Field, Index},
    ValidationIssue as Issue,
};
use serde_json::from_value;
use serde_with::{As, DefaultOnError};
use std::collections::{BTreeMap, BTreeSet};
pub mod configuration;
pub mod fixtures;
mod tests;
type List = As<Vec<DefaultOnError>>;
const MODEL: &str = "model";
const TARGETS: &str = "fallback_models";
const CATEGORY: &str = "fallback_type";
const LITERAL: &str = "Input should be 'general', 'context_window' or 'content_policy'";
const STRING: &str = "Input should be a valid string";
const OBJECT: &str = "Input should be a valid dictionary or object to extract fields from";
#[derive(Debug, Default)]
pub struct Create {
    pub model: String,
    pub fallback_models: Vec<String>,
    pub fallback_type: Kind,
}
#[derive(Debug, thiserror::Error)]
pub enum Invalid {
    #[error("body exceeds 1048576 bytes")]
    TooLarge,
    #[error(transparent)]
    Body(#[from] PatchBodyError),
    #[error("invalid fallback request: {0:?}")]
    Fields(Vec<Issue>),
    #[error("invalid fallback_type")]
    Query,
}
fn issue(name: &str, kind: &'static str, msg: &'static str) -> Issue {
    let loc = vec![Field("body".to_owned()), Field(name.to_owned())];
    Issue { kind, loc, msg }
}
pub fn parse(body: &[u8]) -> Result<Create, Invalid> {
    if body.len() > 0x0010_0000 {
        return Err(Invalid::TooLarge);
    }
    if body.trim_ascii() == b"null" {
        return Err(Invalid::Body(PatchBodyError::Missing));
    }
    let mut fields = decode_ui_settings_patch(body)?;
    let mut issues = Vec::new();
    let mut data = Create::default();
    let blank = "Value error, model must be a non-empty string";
    match fields.remove(MODEL).map(from_value::<String>) {
        None => issues.push(issue(MODEL, "missing", "Field required")),
        Some(Ok(text)) if text.trim().is_empty() => issues.push(issue(MODEL, "value_error", blank)),
        Some(Ok(text)) => text.trim().clone_into(&mut data.model),
        Some(Err(_)) => issues.push(issue(MODEL, "string_type", STRING)),
    }
    let list = "Input should be a valid list";
    match fields.remove(TARGETS).map(List::deserialize) {
        None => issues.push(issue(TARGETS, "missing", "Field required")),
        Some(Err(_)) => issues.push(issue(TARGETS, "list_type", list)),
        Some(Ok(items)) => data.fallback_models = targets(items, &mut issues),
    }
    let category = fields.remove(CATEGORY).unwrap_or_default();
    match from_value::<Option<Kind>>(category) {
        Ok(kind) => data.fallback_type = kind.unwrap_or_default(),
        Err(_) => issues.push(issue(CATEGORY, "literal_error", LITERAL)),
    }
    let extra = "Extra inputs are not permitted";
    for key in fields.keys() {
        issues.push(issue(key, "extra_forbidden", extra));
    }
    if !issues.is_empty() {
        return Err(Invalid::Fields(issues));
    }
    Ok(data)
}
fn targets(items: Vec<Option<String>>, issues: &mut Vec<Issue>) -> Vec<String> {
    let length = items.len();
    let mut names = Vec::with_capacity(length);
    for (index, item) in items.into_iter().enumerate() {
        if let Some(name) = item {
            names.push(name);
        } else {
            let mut problem = issue(TARGETS, "string_type", STRING);
            problem.loc.push(Index(index));
            issues.push(problem);
        }
    }
    let mut seen = BTreeSet::new();
    if length == 0 {
        let msg = "List should have at least 1 item after validation, not 0";
        issues.push(issue(TARGETS, "too_short", msg));
    }
    if length == names.len() && names.iter().any(|name| !seen.insert(name)) {
        let msg = "Value error, fallback_models must not contain duplicates";
        issues.push(issue(TARGETS, "value_error", msg));
    }
    names
}
impl IntoResponse for Invalid {
    fn into_response(self) -> Response {
        let detail = match self {
            Self::TooLarge => vec![issue("body", "too_long", "body exceeds 1048576 bytes")],
            Self::Fields(issues) => issues,
            Self::Query => {
                let loc = vec![Field("query".to_owned()), Field(CATEGORY.to_owned())];
                let kind = "literal_error";
                let msg = LITERAL;
                vec![Issue { kind, loc, msg }]
            }
            Self::Body(error) => {
                let mut loc = vec![Field("body".to_owned())];
                let (kind, msg) = match error {
                    PatchBodyError::Missing => ("missing", "Field required"),
                    PatchBodyError::NotAnObject => ("model_attributes_type", OBJECT),
                    PatchBodyError::JsonInvalid { position } => {
                        loc.push(Index(position));
                        ("json_invalid", "JSON decode error")
                    }
                };
                vec![Issue { kind, loc, msg }]
            }
        };
        let body = Json(BTreeMap::from([("detail", detail)]));
        (StatusCode::UNPROCESSABLE_ENTITY, body).into_response()
    }
}
