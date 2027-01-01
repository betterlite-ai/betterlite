use std::str::FromStr as _;

use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Serialize;
use speedate::{Date, DateTime, DateTimeConfig, TimeConfig};
use strum::EnumMessage as _;

pub const DEFAULT_THRESHOLD: &str = "0.9";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureQuery {
    pub start_date: NaiveDate,
    pub end_date: NaiveDate,
    pub provider: SpendCaptureProvider,
    pub threshold: Decimal,
    pub project_ids: Vec<String>,
}

// public_validation_errors keeps only the type, loc and msg of each pydantic error
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: [&'static str; 2],
    pub msg: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureQueryError {
    pub issues: Vec<ValidationIssue>,
}

// FastAPI decodes the query before the handler runs: every invalid parameter is reported, in declaration order.
pub fn decode_capture_query(raw_query: &[u8]) -> Result<CaptureQuery, CaptureQueryError> {
    let pairs: Vec<(String, String)> = form_urlencoded::parse(raw_query)
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut issues = Vec::new();
    let start_date = date_parameter(&pairs, "start_date", &mut issues);
    let end_date = date_parameter(&pairs, "end_date", &mut issues);
    let provider = provider_parameter(&pairs, &mut issues);
    let threshold = threshold_parameter(&pairs, &mut issues);
    let project_ids = project_ids(&pairs);
    if !issues.is_empty() {
        return Err(CaptureQueryError { issues });
    }
    let (Some(start), Some(end)) = (start_date, end_date) else {
        return Err(CaptureQueryError { issues });
    };
    Ok(CaptureQuery {
        start_date: start,
        end_date: end,
        provider,
        threshold,
        project_ids,
    })
}

fn last_value<'query>(pairs: &'query [(String, String)], name: &str) -> Option<&'query str> {
    pairs
        .iter()
        .rev()
        .find(|(param, _)| param == name)
        .map(|(_, value)| value.as_str())
}

fn date_parameter(
    pairs: &[(String, String)],
    name: &'static str,
    issues: &mut Vec<ValidationIssue>,
) -> Option<NaiveDate> {
    let Some(value) = last_value(pairs, name) else {
        issues.push(missing(name));
        return None;
    };
    let date = if let Ok(calendar) = Date::parse_str_rfc3339(value) {
        calendar
    } else {
        date_from_datetime(value, name, issues)?
    };
    // Both speedate and chrono allow year zero, but Python's date starts at year one.
    if date.year == 0 {
        issues.push(ValidationIssue {
            kind: "date_parsing",
            loc: ["query", name],
            msg: "Input should be a valid date in the format YYYY-MM-DD, year 0 is out of range"
                .to_owned(),
        });
        return None;
    }
    NaiveDate::from_ymd_opt(
        i32::from(date.year),
        u32::from(date.month),
        u32::from(date.day),
    )
}

fn date_from_datetime(
    value: &str,
    name: &'static str,
    issues: &mut Vec<ValidationIssue>,
) -> Option<Date> {
    let time = TimeConfig::builder()
        .microseconds_precision_overflow_behavior("truncate".parse().ok()?)
        .build();
    let config = DateTimeConfig::builder().time_config(time).build();
    let parsed = match DateTime::parse_str_with_config(value, &config) {
        Ok(datetime) => datetime,
        Err(error) => {
            let reason = error.get_documentation().unwrap_or("invalid date");
            issues.push(ValidationIssue {
                kind: "date_from_datetime_parsing",
                loc: ["query", name],
                msg: format!("Input should be a valid date or datetime, {reason}"),
            });
            return None;
        }
    };
    // Pydantic checks the local clock before discarding the offset.
    if parsed.time.total_seconds() != 0 || parsed.time.microsecond != 0 {
        issues.push(ValidationIssue {
            kind: "date_from_datetime_inexact",
            loc: ["query", name],
            msg: "Datetimes provided to dates should have zero time - e.g. be exact dates"
                .to_owned(),
        });
        return None;
    }
    Some(parsed.date)
}

fn provider_parameter(
    pairs: &[(String, String)],
    issues: &mut Vec<ValidationIssue>,
) -> SpendCaptureProvider {
    let Some(value) = last_value(pairs, "provider") else {
        return SpendCaptureProvider::Openai;
    };
    if value != "openai" {
        issues.push(ValidationIssue {
            kind: "literal_error",
            loc: ["query", "provider"],
            msg: "Input should be 'openai'".to_owned(),
        });
    }
    SpendCaptureProvider::Openai
}

fn threshold_parameter(pairs: &[(String, String)], issues: &mut Vec<ValidationIssue>) -> Decimal {
    let Some(text) = last_value(pairs, "threshold") else {
        return Decimal::new(9, 1);
    };
    let Ok(value) = f64::from_str(text) else {
        issues.push(ValidationIssue {
            kind: "float_parsing",
            loc: ["query", "threshold"],
            msg: "Input should be a valid number, unable to parse string as a number".to_owned(),
        });
        return Decimal::ZERO;
    };
    // pydantic checks the upper bound first, so a NaN threshold reports less_than_equal
    if value.is_nan() || value > 1.0_f64 {
        issues.push(ValidationIssue {
            kind: "less_than_equal",
            loc: ["query", "threshold"],
            msg: "Input should be less than or equal to 1".to_owned(),
        });
        return Decimal::ONE;
    }
    if value <= 0.0_f64 {
        issues.push(ValidationIssue {
            kind: "greater_than",
            loc: ["query", "threshold"],
            msg: "Input should be greater than 0".to_owned(),
        });
        return Decimal::ZERO;
    }
    if let Ok(threshold) = Decimal::try_from(value) {
        return threshold;
    }
    issues.push(ValidationIssue {
        kind: "finite_number",
        loc: ["query", "threshold"],
        msg: "Input should be a finite number".to_owned(),
    });
    Decimal::ONE
}

fn project_ids(pairs: &[(String, String)]) -> Vec<String> {
    pairs
        .iter()
        .filter(|(name, _)| name == "project_ids")
        .map(|(_, value)| value.clone())
        .collect()
}

fn missing(name: &'static str) -> ValidationIssue {
    ValidationIssue {
        kind: "missing",
        loc: ["query", name],
        msg: "Field required".to_owned(),
    }
}
