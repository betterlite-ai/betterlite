use std::collections::BTreeMap;

use crate::list_api::plan::query::decode_list_query;
use crate::user_activity::query::{QueryIssue, QueryIssues};

const DEFAULT_PAGE: i64 = 1;
const DEFAULT_PAGE_SIZE: i64 = 10;
const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";

// FastAPI declares only start_date and end_date on /tag/list, so every other query parameter is ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagListQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

// get_tag_daily_activity's query parameters, with pydantic's defaults applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagDailyQuery {
    pub tags: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

#[must_use]
pub fn decode_tag_list_query(bytes: &[u8]) -> TagListQuery {
    let values = decode_list_query(bytes).last_value;
    TagListQuery {
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
    }
}

pub fn decode_tag_query(bytes: &[u8]) -> Result<TagDailyQuery, QueryIssues> {
    let values = decode_list_query(bytes).last_value;
    let mut issues = Vec::new();
    let page = integer(&values, "page", &mut issues).unwrap_or(DEFAULT_PAGE);
    let page_size = integer(&values, "page_size", &mut issues).unwrap_or(DEFAULT_PAGE_SIZE);
    let query = TagDailyQuery {
        tags: values.get("tags").cloned(),
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
        model: values.get("model").cloned(),
        api_key: values.get("api_key").cloned(),
        page,
        page_size,
    };
    if issues.is_empty() {
        Ok(query)
    } else {
        Err(QueryIssues(issues))
    }
}

fn integer(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> Option<i64> {
    let text = values.get(name)?;
    let parsed = parse_int_text(text);
    if parsed.is_none() {
        issues.push(QueryIssue {
            kind: "int_parsing",
            loc: ["query", name],
            msg: String::from(INT_MESSAGE),
        });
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
