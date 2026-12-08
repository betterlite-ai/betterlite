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
    pub api_key_hash: Option<String>,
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
    let page = query_integer(&values, "page", DEFAULT_PAGE, &mut issues);
    let page_size = query_integer(&values, "page_size", DEFAULT_PAGE_SIZE, &mut issues);
    let query = TagDailyQuery {
        tags: values.get("tags").cloned(),
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
        model: values.get("model").cloned(),
        api_key_hash: values.get("api_key").cloned(),
        page,
        page_size,
    };
    if issues.is_empty() {
        Ok(query)
    } else {
        Err(QueryIssues(issues))
    }
}

fn query_integer(
    values: &BTreeMap<String, String>,
    name: &'static str,
    default: i64,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let Some(text) = values.get(name) else {
        return default;
    };
    let Some(parsed) = parse_int_text(text) else {
        issues.push(QueryIssue {
            kind: "int_parsing",
            loc: ["query", name],
            msg: String::from(INT_MESSAGE),
        });
        return default;
    };
    parsed
}

// pydantic trims the text, takes one sign, reads digits joined by single underscores, and drops a zero fraction after the dot
fn parse_int_text(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (negative, unsigned) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, &trimmed[1..]),
        Some(b'+') => (false, &trimmed[1..]),
        _ => (false, trimmed),
    };
    let (whole, fraction) = unsigned
        .split_once('.')
        .map_or((unsigned, None), |(whole, fraction)| {
            (whole, Some(fraction))
        });
    let magnitude = decimal_underscored(whole)?;
    if fraction.is_some_and(|digits| digits.is_empty() || !digits.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    // pydantic keeps the arbitrary-precision total; the query carries i64, so a value past the range saturates at its sign's edge
    Some(if negative {
        i64::try_from(magnitude).map_or(i64::MIN, i64::saturating_neg)
    } else {
        i64::try_from(magnitude).unwrap_or(i64::MAX)
    })
}

// the digits pydantic joins before converting: single underscores only between digits
fn decimal_underscored(text: &str) -> Option<u128> {
    let mut magnitude = 0_u128;
    for part in text.split('_') {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        for byte in part.bytes() {
            magnitude = magnitude
                .saturating_mul(10_u128)
                .saturating_add(u128::from(byte - b'0'));
        }
    }
    Some(magnitude)
}
