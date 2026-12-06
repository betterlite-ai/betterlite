use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;

// The two query parameters team_info declares; key_limit is FastAPI's int with gt=0.
#[derive(Debug)]
pub(crate) struct TeamInfoQuery {
    pub team_id: Option<String>,
    pub key_limit: Option<i64>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct QueryFailure {
    kind: &'static str,
    message: &'static str,
}

pub(crate) fn parse(raw_query: Option<&str>) -> Result<TeamInfoQuery, QueryFailure> {
    let values: BTreeMap<String, String> =
        form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let team_id = values.get("team_id").cloned();
    let key_limit = match values.get("key_limit") {
        None => None,
        Some(text) => Some(parse_key_limit(text)?),
    };
    Ok(TeamInfoQuery { team_id, key_limit })
}

fn parse_key_limit(text: &str) -> Result<i64, QueryFailure> {
    match text.parse::<i64>() {
        Ok(limit) if limit > 0 => Ok(limit),
        Ok(_) => Err(QueryFailure {
            kind: "greater_than",
            message: "Input should be greater than 0",
        }),
        Err(_) => Err(QueryFailure {
            kind: "int_parsing",
            message: "Input should be a valid integer, unable to parse string as an integer",
        }),
    }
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
    detail: Vec<ValidationIssue>,
}

// FastAPI's RequestValidationError body before LiteLLM's public_validation_errors strips input and ctx
pub(crate) fn failure(failure: QueryFailure) -> Response {
    let issue = ValidationIssue {
        kind: failure.kind,
        loc: ["query", "key_limit"],
        msg: failure.message,
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: vec![issue],
        }),
    )
        .into_response()
}
