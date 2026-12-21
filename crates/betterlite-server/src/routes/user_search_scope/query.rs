use std::num::IntErrorKind;

use betterlite_error::envelope::DetailBody;
use betterlite_server_management::team_lists::params::{
    DEFAULT_PAGE, MAX_PAGE_SIZE, MIN_PAGE_SIZE, UI_DEFAULT_PAGE_SIZE, pydantic_integer,
};
use betterlite_server_management::user_search_scope::SearchParams;
use form_urlencoded::parse;
use indexmap::IndexMap;

use crate::tracing_routes::router::ValidationIssue;

const INT_PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";
const PAGE_MINIMUM: &str = "Input should be greater than or equal to 1";
const PAGE_SIZE_MAXIMUM: &str = "Input should be less than or equal to 100";

// FastAPI's binding of ui_view_users' query: five optional strings, then page with ge=1 and page_size with ge=1, le=100
pub(super) fn decode_query(
    raw: Option<&str>,
) -> Result<SearchParams, DetailBody<Vec<ValidationIssue>>> {
    let values = query_values(raw);
    let mut params = SearchParams {
        user_id: values.get("user_id").cloned(),
        user_email: values.get("user_email").cloned(),
        search: values.get("search").cloned(),
        team_id: values.get("team_id").cloned(),
        page: DEFAULT_PAGE,
        page_size: UI_DEFAULT_PAGE_SIZE,
    };
    let mut issues = Vec::new();
    if let Some(raw_page) = values.get("page") {
        match query_int(raw_page) {
            Some(chosen) if chosen < MIN_PAGE_SIZE => {
                issues.push(issue("greater_than_equal", "page", PAGE_MINIMUM));
            }
            Some(chosen) => params.page = chosen,
            None => issues.push(issue("int_parsing", "page", INT_PARSING)),
        }
    }
    if let Some(raw_size) = values.get("page_size") {
        match query_int(raw_size) {
            Some(chosen) if chosen < MIN_PAGE_SIZE => {
                issues.push(issue("greater_than_equal", "page_size", PAGE_MINIMUM));
            }
            Some(chosen) if chosen > MAX_PAGE_SIZE => {
                issues.push(issue("less_than_equal", "page_size", PAGE_SIZE_MAXIMUM));
            }
            Some(chosen) => params.page_size = chosen,
            None => issues.push(issue("int_parsing", "page_size", INT_PARSING)),
        }
    }
    if !issues.is_empty() {
        return Err(DetailBody { detail: issues });
    }
    Ok(params)
}

// Starlette keeps the last value of a repeated parameter, and so does collecting into a map
fn query_values(raw: Option<&str>) -> IndexMap<String, String> {
    parse(raw.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

// pydantic's int binding: a plain integer saturates at i64's edges, then the shared text grammar
fn query_int(raw: &str) -> Option<i64> {
    let text = raw.trim();
    match text.parse::<i64>() {
        Ok(value) => Some(value),
        Err(error) if error.kind() == &IntErrorKind::PosOverflow => Some(i64::MAX),
        Err(error) if error.kind() == &IntErrorKind::NegOverflow => Some(i64::MIN),
        Err(_) => pydantic_integer(text),
    }
}

fn issue(kind: &'static str, field: &'static str, message: &'static str) -> ValidationIssue {
    ValidationIssue {
        kind,
        loc: vec![String::from("query"), String::from(field)],
        msg: message,
    }
}

mod tests;
