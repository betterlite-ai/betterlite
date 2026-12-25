use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::error_body::ModelError;
use betterlite_server_base::model_query::read_query;
use betterlite_server_management::key_list::query::QueryIssue;
use betterlite_server_management::key_list::query::values::{IntegerBounds, integer_param};

use crate::agent_endpoints::search::DEFAULT_AGENT_SEARCH_TOP_K;

const BOOL_PARSING: &str = "Input should be a valid boolean, unable to interpret input";
const STRING_TOO_SHORT: &str = "String should have at least 1 character";
// B4783's DEFAULT_AGENT_SEARCH_TOP_K is 5, and IntegerBounds carries the default as an i64.
const TOP_K_BOUNDS: IntegerBounds = IntegerBounds {
    name: "top_k",
    default: 5,
    minimum: 1,
    maximum: 100,
};

// The typed query parameters of GET /v1/agents, after FastAPI's validation passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentListQuery {
    pub health_check: bool,
    pub query: Option<String>,
    pub top_k: usize,
}

fn issue(kind: &'static str, name: &'static str, message: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: String::from(message),
    }
}

// LiteLLM's Query(False): read_query reads pydantic's spellings and names each rejected value.
fn health_check_param(raw: Option<&str>, issues: &mut Vec<QueryIssue>) -> bool {
    match read_query::<1>(raw, ["health_check"]) {
        Ok((_, [health_check])) => health_check,
        Err(ModelError::InvalidFlags(names)) => {
            for name in names {
                issues.push(issue("bool_parsing", name, BOOL_PARSING));
            }
            false
        }
        Err(ModelError::Detail(_, _) | ModelError::Unsupported(_)) => false,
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

// Query(ge=1, le=100): the shared integer_param pushes the issues and answers the default.
fn top_k_param(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> usize {
    let value = integer_param(
        values.get("top_k").map(String::as_str),
        TOP_K_BOUNDS,
        issues,
    );
    usize::try_from(value).unwrap_or(DEFAULT_AGENT_SEARCH_TOP_K)
}

// The three parameters in signature order, each issue collected the way FastAPI collects all of them.
pub fn parse_list_query(raw: Option<&str>) -> Result<AgentListQuery, Vec<QueryIssue>> {
    // with no flag names read_query cannot reject a query, so its error reads as no parameters
    let (values, _) = read_query::<0>(raw, []).unwrap_or_default();
    let mut issues = Vec::new();
    let health_check = health_check_param(raw, &mut issues);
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
        Json(DetailBody { detail: issues }),
    )
        .into_response()
}
