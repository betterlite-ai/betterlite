use std::num::IntErrorKind;

use betterlite_server_management::team_list_query::conditions::TeamIdSearchMatch;
use betterlite_server_management::team_lists::params::{
    DEFAULT_PAGE, LegacyParams, MAX_PAGE_SIZE, MIN_PAGE_SIZE, UI_DEFAULT_PAGE_SIZE, UiParams,
    V2_DEFAULT_PAGE_SIZE, V2Params,
};
use form_urlencoded::parse;
use indexmap::IndexMap;

use crate::tracing_routes::router::{ValidationBody, ValidationIssue};

const INT_PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";
const PAGE_MINIMUM: &str = "Input should be greater than or equal to 1";
const PAGE_SIZE_MAXIMUM: &str = "Input should be less than or equal to 100";
const SEARCH_MATCH_LITERAL: &str = "Input should be 'exact' or 'prefix'";

pub(super) fn decode_legacy_query(raw: Option<&str>) -> LegacyParams {
    let values = query_values(raw);
    LegacyParams {
        user_id: values.get("user_id").cloned(),
        organization_id: values.get("organization_id").cloned(),
    }
}

pub(super) fn decode_v2_query(raw: Option<&str>) -> Result<V2Params, ValidationBody> {
    let values = query_values(raw);
    let mut params = V2Params {
        user_id: values.get("user_id").cloned(),
        organization_id: values.get("organization_id").cloned(),
        team_id: values.get("team_id").cloned(),
        team_alias: values.get("team_alias").cloned(),
        search: values.get("search").cloned(),
        search_team_id_match: TeamIdSearchMatch::Exact,
        page: DEFAULT_PAGE,
        page_size: V2_DEFAULT_PAGE_SIZE,
        sort_by: None,
        sort_order: String::from("asc"),
        status: None,
    };
    let mut issues = Vec::new();
    bind_search_match(&values, &mut params, &mut issues);
    bind_paging(
        &values,
        &mut params.page,
        &mut params.page_size,
        &mut issues,
    );
    params.sort_by = values.get("sort_by").cloned();
    if let Some(sort_order) = values.get("sort_order") {
        params.sort_order = sort_order.clone();
    }
    params.status = values.get("status").cloned();
    if !issues.is_empty() {
        return Err(ValidationBody { detail: issues });
    }
    Ok(params)
}

fn bind_search_match(
    values: &IndexMap<String, String>,
    params: &mut V2Params,
    issues: &mut Vec<ValidationIssue>,
) {
    let Some(wanted) = values.get("search_team_id_match") else {
        return;
    };
    match wanted.as_str() {
        "exact" => params.search_team_id_match = TeamIdSearchMatch::Exact,
        "prefix" => params.search_team_id_match = TeamIdSearchMatch::Prefix,
        _ => issues.push(issue(
            "literal_error",
            "search_team_id_match",
            SEARCH_MATCH_LITERAL,
        )),
    }
}

pub(super) fn decode_ui_query(raw: Option<&str>) -> Result<UiParams, ValidationBody> {
    let values = query_values(raw);
    let mut params = UiParams {
        team_id: values.get("team_id").cloned(),
        team_alias: values.get("team_alias").cloned(),
        page: DEFAULT_PAGE,
        page_size: UI_DEFAULT_PAGE_SIZE,
    };
    let mut issues = Vec::new();
    bind_paging(
        &values,
        &mut params.page,
        &mut params.page_size,
        &mut issues,
    );
    if !issues.is_empty() {
        return Err(ValidationBody { detail: issues });
    }
    Ok(params)
}

// pydantic binds page and page_size the same way on both management queries
fn bind_paging(
    values: &IndexMap<String, String>,
    page: &mut i64,
    page_size: &mut i64,
    issues: &mut Vec<ValidationIssue>,
) {
    if let Some(raw_page) = values.get("page") {
        match query_int(raw_page) {
            Some(chosen) if chosen < 1 => {
                issues.push(issue("greater_than_equal", "page", PAGE_MINIMUM));
            }
            Some(chosen) => *page = chosen,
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
            Some(chosen) => *page_size = chosen,
            None => issues.push(issue("int_parsing", "page_size", INT_PARSING)),
        }
    }
}

// Starlette keeps the last value of a repeated parameter, and so does collecting into a map
fn query_values(raw: Option<&str>) -> IndexMap<String, String> {
    parse(raw.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

// pydantic's int binding: python int(), then a float string whose fraction is all zeros
pub(super) fn query_int(raw: &str) -> Option<i64> {
    let text = raw.trim();
    match text.parse::<i64>() {
        Ok(value) => Some(value),
        Err(error) if error.kind() == &IntErrorKind::PosOverflow => Some(i64::MAX),
        Err(error) if error.kind() == &IntErrorKind::NegOverflow => Some(i64::MIN),
        Err(_) => fractional_int(text),
    }
}

fn fractional_int(text: &str) -> Option<i64> {
    let (whole, fraction) = text.split_once('.')?;
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte == b'0') {
        return None;
    }
    let (negative, digits) = match whole.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, whole),
    };
    // an empty whole fails the parse like any other text that is not a digit run
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let magnitude: i64 = digits.parse().ok()?;
    if negative {
        return magnitude.checked_neg();
    }
    Some(magnitude)
}

fn issue(kind: &'static str, field: &'static str, message: &'static str) -> ValidationIssue {
    ValidationIssue {
        kind,
        loc: vec![String::from("query"), String::from(field)],
        msg: message,
    }
}
