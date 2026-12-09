use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::key_list::query::{QueryIssue, ValidationBody};

use crate::agent_endpoints::search::DEFAULT_AGENT_SEARCH_TOP_K;

const BOOL_PARSING: &str = "Input should be a valid boolean, unable to interpret input";
const INT_PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";
const STRING_TOO_SHORT: &str = "String should have at least 1 character";
const TOP_K_MIN: i64 = 1;
const TOP_K_MAX: i64 = 100;

// The typed query parameters of GET /v1/agents, after FastAPI's validation passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentListQuery {
    pub health_check: bool,
    pub query: Option<String>,
    pub top_k: usize,
}

// Starlette's query decoding: a repeated scalar keeps its last value.
fn query_values(raw: Option<&str>) -> BTreeMap<String, String> {
    form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn issue(kind: &'static str, name: &'static str, message: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: String::from(message),
    }
}

// LiteLLM's Query(False) accepts the strings pydantic reads as a boolean, without trimming.
fn health_check_param(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> bool {
    let Some(text) = values.get("health_check") else {
        return false;
    };
    match text.to_ascii_lowercase().as_str() {
        // ast-grep-ignore: no-python-habits - pydantic's bool_parsing spells out these literals; betterlite_env::flag drops t, f, y and n and reads an empty value as unset
        "0" | "off" | "f" | "false" | "n" | "no" => false,
        // ast-grep-ignore: no-python-habits - the same bool_parsing list for true values
        "1" | "on" | "t" | "true" | "y" | "yes" => true,
        _ => {
            issues.push(issue("bool_parsing", "health_check", BOOL_PARSING));
            false
        }
    }
}

// Query(min_length=1): an empty string is too short, a missing parameter is no query at all.
fn query_param(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> Option<String> {
    let query = values.get("query")?;
    if query.is_empty() {
        issues.push(issue("string_too_short", "query", STRING_TOO_SHORT));
        return None;
    }
    Some(query.clone())
}

// Query(ge=1, le=100) with the default of DEFAULT_AGENT_SEARCH_TOP_K.
fn top_k_param(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> usize {
    let Some(text) = values.get("top_k") else {
        return DEFAULT_AGENT_SEARCH_TOP_K;
    };
    let Ok(value) = text.parse::<i64>() else {
        issues.push(issue("int_parsing", "top_k", INT_PARSING));
        return DEFAULT_AGENT_SEARCH_TOP_K;
    };
    if value < TOP_K_MIN {
        issues.push(issue(
            "greater_than_equal",
            "top_k",
            "Input should be greater than or equal to 1",
        ));
        return DEFAULT_AGENT_SEARCH_TOP_K;
    }
    if value > TOP_K_MAX {
        issues.push(issue(
            "less_than_equal",
            "top_k",
            "Input should be less than or equal to 100",
        ));
        return DEFAULT_AGENT_SEARCH_TOP_K;
    }
    usize::try_from(value).unwrap_or(DEFAULT_AGENT_SEARCH_TOP_K)
}

// The three parameters in signature order, each issue collected the way FastAPI collects all of them.
pub fn parse_list_query(raw: Option<&str>) -> Result<AgentListQuery, Vec<QueryIssue>> {
    let values = query_values(raw);
    let mut issues = Vec::new();
    let health_check = health_check_param(&values, &mut issues);
    let query = query_param(&values, &mut issues);
    let top_k = top_k_param(&values, &mut issues);
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(AgentListQuery {
        health_check,
        query,
        top_k,
    })
}

// The 422 body FastAPI writes for a request whose query parameters fail validation.
pub(crate) fn validation_response(issues: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: issues }),
    )
        .into_response()
}
