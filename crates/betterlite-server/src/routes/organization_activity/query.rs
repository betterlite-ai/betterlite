use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use axum::response::Response;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use serde::Serialize;

use crate::spend::totals::query::ParsedInteger;
use crate::spend::totals::query::parse_pydantic_integer;

const PAGE_PARAM: &str = "page";
const PAGE_SIZE_PARAM: &str = "page_size";
const INTEGER_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";

// the query's last values beside the route's own pagination parameters, which FastAPI validates
pub(super) struct DecodedQuery {
    pub values: BTreeMap<String, String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
    pub invalid: Vec<&'static str>,
}

pub(super) fn decode_query(raw_query: Option<&str>) -> DecodedQuery {
    let values = decode_list_query(raw_query.unwrap_or_default().as_bytes()).last_value;
    let mut invalid = Vec::new();
    let page = pagination(&values, PAGE_PARAM, &mut invalid);
    let page_size = pagination(&values, PAGE_SIZE_PARAM, &mut invalid);
    DecodedQuery {
        values,
        page,
        page_size,
        invalid,
    }
}

fn pagination(
    values: &BTreeMap<String, String>,
    parameter: &'static str,
    invalid: &mut Vec<&'static str>,
) -> Option<i64> {
    let text = values.get(parameter)?;
    match parse_pydantic_integer(text) {
        ParsedInteger::Value(value) => Some(value),
        ParsedInteger::AboveSignedRange
        | ParsedInteger::BelowSignedRange
        | ParsedInteger::Invalid => {
            invalid.push(parameter);
            None
        }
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

pub(super) fn invalid_pagination(parameters: &[&'static str]) -> Response {
    let detail = parameters
        .iter()
        .copied()
        .map(|parameter| ValidationIssue {
            kind: "int_parsing",
            loc: ["query", parameter],
            msg: INTEGER_MESSAGE,
        })
        .collect();
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail }),
    )
        .into_response()
}
