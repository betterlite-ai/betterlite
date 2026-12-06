use std::collections::BTreeMap;

use form_urlencoded::parse;
use serde::Serialize;

const PAGE: i64 = 1;
const PAGE_SIZE: i64 = 50;
const PAGE_SIZE_LIMIT: i64 = 1000;
const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";
const BOOL_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserActivityQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key_hash: Option<String>,
    pub user_id: Option<String>,
    pub page: i64,
    pub page_size: i64,
    pub timezone: Option<i64>,
    pub include_current_utc_day: bool,
}

// LiteLLM's RequestValidationError handler sends only type, loc and msg
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: [&'static str; 2],
    pub msg: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryIssues(pub Vec<QueryIssue>);

impl UserActivityQuery {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            start_date: None,
            end_date: None,
            model: None,
            api_key_hash: None,
            user_id: None,
            page: PAGE,
            page_size: PAGE_SIZE,
            timezone: None,
            include_current_utc_day: false,
        }
    }
}

pub fn decode(raw_query: Option<&str>) -> Result<UserActivityQuery, QueryIssues> {
    // Starlette's QueryParams keeps the last value of a repeated parameter, so only that one is validated
    let values: BTreeMap<String, String> = parse(raw_query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect();
    let mut issues = Vec::new();
    let mut query = UserActivityQuery::new();
    query.start_date = values.get("start_date").cloned();
    query.end_date = values.get("end_date").cloned();
    query.model = values.get("model").cloned();
    query.api_key_hash = values.get("api_key").cloned();
    query.user_id = values.get("user_id").cloned();
    let (page, page_size) = decode_bounds(&values, &mut issues);
    query.page = page;
    query.page_size = page_size;
    query.timezone = integer(
        &mut issues,
        "timezone",
        values.get("timezone").map(String::as_str),
    );
    query.include_current_utc_day = flag(&values, &mut issues);
    if issues.is_empty() {
        Ok(query)
    } else {
        Err(QueryIssues(issues))
    }
}

fn decode_bounds(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> (i64, i64) {
    let page = integer(issues, "page", values.get("page").map(String::as_str)).unwrap_or(PAGE);
    if page < PAGE {
        issues.push(issue(
            "greater_than_equal",
            "page",
            "Input should be greater than or equal to 1",
        ));
    }
    let page_size = integer(
        issues,
        "page_size",
        values.get("page_size").map(String::as_str),
    )
    .unwrap_or(PAGE_SIZE);
    if page_size < 1 {
        issues.push(issue(
            "greater_than_equal",
            "page_size",
            "Input should be greater than or equal to 1",
        ));
    } else if page_size > PAGE_SIZE_LIMIT {
        issues.push(issue(
            "less_than_equal",
            "page_size",
            "Input should be less than or equal to 1000",
        ));
    }
    (page, page_size)
}

fn flag(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> bool {
    let Some(text) = values.get("include_current_utc_day").map(String::as_str) else {
        return false;
    };
    match boolean(text) {
        Some(value) => value,
        None => {
            issues.push(issue(
                "bool_parsing",
                "include_current_utc_day",
                BOOL_MESSAGE,
            ));
            false
        }
    }
}

fn integer(issues: &mut Vec<QueryIssue>, name: &'static str, value: Option<&str>) -> Option<i64> {
    let Some(text) = value else {
        return None;
    };
    match parse_int_text(text) {
        Some(parsed) => Some(parsed),
        None => {
            issues.push(issue("int_parsing", name, INT_MESSAGE));
            None
        }
    }
}

// pydantic reads an int from text: surrounding whitespace, one sign, digits with single underscores between them, and a zero fraction past a dot
fn parse_int_text(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (negative, unsigned) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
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

fn issue(kind: &'static str, name: &'static str, message: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: message.to_owned(),
    }
}
