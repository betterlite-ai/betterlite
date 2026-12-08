use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_server_management::model_info_v2::pipeline::Query;
use form_urlencoded::parse;
use serde::Serialize;

const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";
const BOOL_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";
const MINIMUM_MESSAGE: &str = "Input should be greater than or equal to 1";

// LiteLLM's RequestValidationError handler sends only type, loc and msg, in parameter declaration order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct QueryIssue {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) loc: [&'static str; 2],
    pub(super) msg: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct QueryIssues(pub(super) Vec<QueryIssue>);

#[derive(Serialize)]
struct IssuesBody {
    detail: Vec<QueryIssue>,
}

impl IntoResponse for QueryIssues {
    fn into_response(self) -> Response {
        let body = IssuesBody { detail: self.0 };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}

// The GET /v2/model/info query parameters, decoded as pydantic validates them.
pub(super) fn decode(raw_query: Option<&str>) -> Result<Query, QueryIssues> {
    // Starlette keeps the last value of a repeated parameter, and so does collecting into a map
    let values: BTreeMap<String, String> = parse(raw_query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    let mut issues = Vec::new();
    let user_models_only = flag(&values, "user_models_only", &mut issues);
    let include_team_models = flag(&values, "include_team_models", &mut issues);
    let debug = flag(&values, "debug", &mut issues);
    let page = bound(&values, "page", 1, &mut issues);
    let size = bound(&values, "size", 50, &mut issues);
    let exclude_auto_routers = flag(&values, "exclude_auto_routers", &mut issues);
    let wildcard_only = flag(&values, "wildcard_only", &mut issues);
    if !issues.is_empty() {
        return Err(QueryIssues(issues));
    }
    let query = Query {
        model: values.get("model").cloned(),
        user_models_only,
        include_team_models,
        debug,
        page,
        size,
        search: values.get("search").cloned(),
        model_id: values.get("modelId").cloned(),
        team_id: values.get("teamId").cloned(),
        sort_by: values.get("sortBy").cloned(),
        sort_order: values
            .get("sortOrder")
            .cloned()
            .or_else(|| Some("asc".to_owned())),
        exclude_auto_routers,
        access_group: values.get("access_group").cloned(),
        wildcard_only,
    };
    Ok(query)
}

fn bound(
    values: &BTreeMap<String, String>,
    name: &'static str,
    default: i64,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let parsed = integer(values.get(name).map(String::as_str), name, issues).unwrap_or(default);
    if parsed < 1 {
        issues.push(issue("greater_than_equal", name, MINIMUM_MESSAGE));
    }
    parsed
}

fn flag(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> bool {
    let Some(text) = values.get(name).map(String::as_str) else {
        return false;
    };
    let parsed = boolean(text);
    if parsed.is_none() {
        issues.push(issue("bool_parsing", name, BOOL_MESSAGE));
    }
    parsed.unwrap_or_default()
}

fn integer(value: Option<&str>, name: &'static str, issues: &mut Vec<QueryIssue>) -> Option<i64> {
    let text = value?;
    let parsed = parse_int_text(text);
    if parsed.is_none() {
        issues.push(issue("int_parsing", name, INT_MESSAGE));
    }
    parsed
}

// pydantic reads an int from text: surrounding whitespace, one sign, digits with single underscores between them, and a zero fraction past a dot
fn parse_int_text(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (negative, unsigned) = trimmed.strip_prefix('-').map_or_else(
        || (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
        |rest| (true, rest),
    );
    let mut characters = unsigned.chars().peekable();
    let mut magnitude = 0_u128;
    let mut after_digit = false;
    let mut fraction = false;
    let mut fraction_zero = false;
    while let Some(character) = characters.next() {
        if fraction {
            if character != '0' {
                return None;
            }
            fraction_zero = true;
            continue;
        }
        if character == '.' {
            fraction = true;
            continue;
        }
        if character == '_' && after_digit && characters.peek().is_some_and(char::is_ascii_digit) {
            continue;
        }
        let digit = character.to_digit(10)?;
        magnitude = magnitude
            .saturating_mul(10_u128)
            .saturating_add(u128::from(digit));
        after_digit = true;
    }
    if !after_digit || (fraction && !fraction_zero) {
        return None;
    }
    Some(int_from_magnitude(magnitude, negative))
}

// pydantic keeps the arbitrary-precision total; the query carries i64, so a value past the range saturates at its sign's edge
fn int_from_magnitude(magnitude: u128, negative: bool) -> i64 {
    if negative {
        i64::try_from(magnitude).map_or(i64::MIN, i64::saturating_neg)
    } else {
        i64::try_from(magnitude).unwrap_or(i64::MAX)
    }
}

fn boolean(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        // ast-grep-ignore: no-python-habits - pydantic's bool_parsing spells out these literals; betterlite_env::flag drops t, f, y and n and reads an empty value as unset
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        // ast-grep-ignore: no-python-habits - the same bool_parsing list for true values
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        _ => None,
    }
}

fn issue(kind: &'static str, name: &'static str, msg: &'static str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg,
    }
}
