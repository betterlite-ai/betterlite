use std::collections::BTreeMap;

use super::OrganizationActivityQuery;
use crate::list_api::plan::query::decode_list_query;

// FastAPI validates the route's own pagination parameters in their declared order and keeps every error
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPagination {
    pub issues: Vec<InvalidPaginationParameter>,
}

// one refused pagination value: the parameter's name and the text FastAPI echoes as the issue's input
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidPaginationParameter {
    pub parameter: &'static str,
    pub input: String,
}

pub fn decode(raw_query: Option<&str>) -> Result<OrganizationActivityQuery, InvalidPagination> {
    let values = decode_list_query(raw_query.unwrap_or_default().as_bytes()).last_value;
    let mut invalid = Vec::new();
    let page = pagination(&values, "page", 1_i64, &mut invalid);
    let page_size = pagination(&values, "page_size", 10_i64, &mut invalid);
    if !invalid.is_empty() {
        return Err(InvalidPagination { issues: invalid });
    }
    Ok(OrganizationActivityQuery {
        organization_ids: values.get("organization_ids").cloned(),
        exclude_organization_ids: values.get("exclude_organization_ids").cloned(),
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
        model: values.get("model").cloned(),
        api_key: values.get("api_key").cloned(),
        page,
        page_size,
    })
}

fn pagination(
    values: &BTreeMap<String, String>,
    parameter: &'static str,
    default: i64,
    invalid: &mut Vec<InvalidPaginationParameter>,
) -> i64 {
    let Some(text) = values.get(parameter) else {
        return default;
    };
    let Some(value) = parse_integer(text) else {
        invalid.push(InvalidPaginationParameter {
            parameter,
            input: text.clone(),
        });
        return default;
    };
    value
}

// pydantic reads a JSON int from text: digits with single underscores, an optional sign, and a zero fraction
fn parse_integer(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (negative, unsigned) = trimmed.strip_prefix('-').map_or_else(
        || (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
        |rest| (true, rest),
    );
    let (whole, fraction) = unsigned
        .split_once('.')
        .map_or((unsigned, None), |(whole, fraction)| {
            (whole, Some(fraction))
        });
    if let Some(decimals) = fraction
        && (decimals.is_empty() || !decimals.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    let magnitude = i128::try_from(parse_digits(whole)?).ok()?;
    let value = if negative {
        magnitude.checked_neg()?
    } else {
        magnitude
    };
    i64::try_from(value).ok()
}

fn parse_digits(digits: &str) -> Option<u128> {
    let mut magnitude = 0_u128;
    let mut after_digit = false;
    for byte in digits.bytes() {
        if byte.is_ascii_digit() {
            let digit = u128::from(byte).checked_sub(u128::from(b'0'))?;
            magnitude = magnitude.checked_mul(10)?.checked_add(digit)?;
            after_digit = true;
        } else if byte == b'_' && after_digit {
            after_digit = false;
        } else {
            return None;
        }
    }
    after_digit.then_some(magnitude)
}
