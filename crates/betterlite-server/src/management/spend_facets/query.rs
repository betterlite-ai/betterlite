use std::collections::BTreeSet;

use betterlite_server_management::list_api::plan::query::{DecodedQuery, decode_list_query};
use betterlite_server_management::list_api::problem::{
    LocPart, ManagementProblem, ValidationErrorDetail, reject_unknown_query_params,
    request_validation_problem,
};
use chrono::{DateTime, TimeZone as _, Utc};
use speedate::Date as SpeedateDate;
use speedate::DateTime as SpeedateDateTime;
use speedate::DateTimeConfig;
use speedate::MicrosecondsPrecisionOverflowBehavior;
use speedate::TimeConfig;

pub(super) const GTE_PARAM: &str = "filter[startTime][gte]";
pub(super) const LTE_PARAM: &str = "filter[startTime][lte]";
pub(super) const Q_PARAM: &str = "q";
pub(super) const PAGE_PARAM: &str = "page";
pub(super) const PAGE_SIZE_PARAM: &str = "page_size";

const DEFAULT_PAGE: u64 = 1;
const DEFAULT_PAGE_SIZE: u64 = 50;
const MAX_PAGE_SIZE: u64 = 100;
const DECLARED: [&str; 5] = [GTE_PARAM, LTE_PARAM, Q_PARAM, PAGE_PARAM, PAGE_SIZE_PARAM];

// the column a facet route names; the SQL identifier is a closed set, never a caller string
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    EndUser,
    User,
}

impl Column {
    pub(super) const fn sql(self) -> &'static str {
        match self {
            Self::EndUser => "end_user",
            Self::User => "\"user\"",
        }
    }

    pub(super) const fn failure_detail(self) -> &'static str {
        match self {
            Self::EndUser => "Failed to list spend log end users.",
            Self::User => "Failed to list spend log users.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendFacetQuery {
    pub window: Window,
    pub pattern: Option<String>,
    pub page: u64,
    pub page_size: u64,
}

// the route and the fuzz target both enter through the raw bytes, so one decoder covers both
pub fn decode_spend_facet_query_bytes(raw: &[u8]) -> Result<SpendFacetQuery, ManagementProblem> {
    let decoded = decode_list_query(raw);
    decode_spend_facet_query(&decoded)
}

// FastAPI reads the last value of a repeated scalar query parameter, and B1701's decoder keeps it
pub fn decode_spend_facet_query(
    decoded: &DecodedQuery,
) -> Result<SpendFacetQuery, ManagementProblem> {
    let declared: BTreeSet<&str> = DECLARED.iter().copied().collect();
    let received: Vec<String> = decoded.pairs.iter().map(|(name, _)| name.clone()).collect();
    reject_unknown_query_params(&received, &declared)?;
    let mut errors = Vec::new();
    let start = datetime_value(decoded, GTE_PARAM, &mut errors);
    let end = datetime_value(decoded, LTE_PARAM, &mut errors);
    let page = page_value(decoded, &mut errors);
    let page_size = page_size_value(decoded, &mut errors);
    if !errors.is_empty() {
        return Err(ManagementProblem(request_validation_problem(&errors)));
    }
    let (Some(start), Some(end)) = (start, end) else {
        // every missing bound pushed an error, so the branch is unreachable
        return Err(ManagementProblem(request_validation_problem(&errors)));
    };
    Ok(SpendFacetQuery {
        window: Window { start, end },
        pattern: decoded
            .last_value
            .get(Q_PARAM)
            .filter(|value| !value.is_empty())
            .cloned(),
        page,
        page_size,
    })
}

fn validation_error(name: &str, kind: &str, message: &str) -> ValidationErrorDetail {
    ValidationErrorDetail {
        error_type: kind.to_owned(),
        loc: vec![
            LocPart::Field("query".to_owned()),
            LocPart::Field(name.to_owned()),
        ],
        msg: message.to_owned(),
    }
}

fn datetime_value(
    decoded: &DecodedQuery,
    name: &str,
    errors: &mut Vec<ValidationErrorDetail>,
) -> Option<DateTime<Utc>> {
    let Some(raw) = decoded.last_value.get(name) else {
        errors.push(validation_error(name, "missing", "Field required"));
        return None;
    };
    match pydantic_datetime(raw) {
        Some(value) => Some(value),
        None => {
            errors.push(validation_error(
                name,
                "datetime_parsing",
                "Input should be a valid datetime",
            ));
            None
        }
    }
}

// pydantic reads a datetime with speedate, so the route accepts the separators, minute precision,
// offsets and date-only form the reference accepts, and truncates fractions past a microsecond
fn pydantic_datetime(text: &str) -> Option<DateTime<Utc>> {
    let precision = TimeConfig::builder()
        .microseconds_precision_overflow_behavior(MicrosecondsPrecisionOverflowBehavior::Truncate)
        .build();
    let config = DateTimeConfig::builder().time_config(precision).build();
    let parsed = match SpeedateDateTime::parse_str_with_config(text, &config) {
        Ok(parsed) => Ok(parsed),
        Err(_error) => SpeedateDate::parse_str(text)
            .and_then(|date| SpeedateDateTime::from_timestamp(date.timestamp(), 0)),
    };
    let parsed = parsed.ok()?;
    let nanoseconds = parsed.time.microsecond.checked_mul(1_000)?;
    Utc.timestamp_opt(parsed.timestamp_tz(), nanoseconds)
        .single()
}

// pydantic parses the integer first and applies the bound second, so a negative page reports the bound
fn integer_value(
    decoded: &DecodedQuery,
    name: &str,
    errors: &mut Vec<ValidationErrorDetail>,
) -> Option<u64> {
    let raw = decoded.last_value.get(name)?;
    let Some((negative, magnitude)) = parse_integer(raw) else {
        errors.push(validation_error(
            name,
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
        ));
        return None;
    };
    if negative || magnitude == 0 {
        errors.push(validation_error(
            name,
            "greater_than_equal",
            "Input should be greater than or equal to 1",
        ));
        return None;
    }
    Some(u64::try_from(magnitude).unwrap_or(u64::MAX))
}

fn parse_integer(raw: &str) -> Option<(bool, u128)> {
    let trimmed = raw.trim();
    let negative = trimmed.starts_with('-');
    let digits = trimmed.strip_prefix(['-', '+']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut magnitude = 0_u128;
    for byte in digits.bytes() {
        let digit = byte.checked_sub(b'0')?;
        // pydantic parses the integer first and the bound second, so a value past every native
        // range still has to be classified by that bound: saturation keeps its sign and size
        magnitude = magnitude
            .saturating_mul(10)
            .saturating_add(u128::from(digit));
    }
    Some((negative, magnitude))
}

fn page_value(decoded: &DecodedQuery, errors: &mut Vec<ValidationErrorDetail>) -> u64 {
    if !decoded.last_value.contains_key(PAGE_PARAM) {
        return DEFAULT_PAGE;
    }
    integer_value(decoded, PAGE_PARAM, errors).unwrap_or(DEFAULT_PAGE)
}

fn page_size_value(decoded: &DecodedQuery, errors: &mut Vec<ValidationErrorDetail>) -> u64 {
    if !decoded.last_value.contains_key(PAGE_SIZE_PARAM) {
        return DEFAULT_PAGE_SIZE;
    }
    let Some(size) = integer_value(decoded, PAGE_SIZE_PARAM, errors) else {
        return DEFAULT_PAGE_SIZE;
    };
    if size > MAX_PAGE_SIZE {
        errors.push(validation_error(
            PAGE_SIZE_PARAM,
            "less_than_equal",
            "Input should be less than or equal to 100",
        ));
        return DEFAULT_PAGE_SIZE;
    }
    size
}
