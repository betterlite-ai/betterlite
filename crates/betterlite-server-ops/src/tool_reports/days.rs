use betterlite_server_management::list_api::plan::query::decode_list_query;
use chrono::{DateTime, Days, NaiveDate, NaiveDateTime, Utc};

use crate::tool_reports::error::ToolReportError;

const DEFAULT_WINDOW_DAYS: u64 = 30;
const DATE_FORMAT: &str = "%Y-%m-%d";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendWindow {
    pub start_date: String,
    pub end_date: String,
}

// LiteLLM parses end_date first, then start_date, and an absent or empty param takes the default.
pub fn spend_window(raw_query: &[u8], now: DateTime<Utc>) -> Result<SpendWindow, ToolReportError> {
    let query = decode_list_query(raw_query);
    let end_day = match day_start(query.last_value.get("end_date").map(String::as_str))? {
        Some(day) => day,
        None => now.date_naive(),
    };
    let start_day = match day_start(query.last_value.get("start_date").map(String::as_str))? {
        Some(day) => day,
        None => end_day
            .checked_sub_days(Days::new(DEFAULT_WINDOW_DAYS))
            .ok_or_else(|| ToolReportError::Failed {
                detail: String::from("the start date falls before the first representable day"),
            })?,
    };
    Ok(SpendWindow {
        start_date: start_day.format(DATE_FORMAT).to_string(),
        end_date: end_day.format(DATE_FORMAT).to_string(),
    })
}

// Python's `if not value` reads an absent or empty param as unset, and strptime runs on the stripped text.
fn day_start(value: Option<&str>) -> Result<Option<NaiveDate>, ToolReportError> {
    let Some(text) = value else {
        return Ok(None);
    };
    if text.is_empty() {
        return Ok(None);
    }
    match parse_day_text(text.trim()) {
        Some(day) => Ok(Some(day)),
        None => Err(ToolReportError::InvalidDate {
            value: text.to_owned(),
        }),
    }
}

// The logs filter appends a clock time to the raw param and ignores a value that does not parse.
#[must_use]
pub fn log_bounds(
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> (Option<NaiveDateTime>, Option<NaiveDateTime>) {
    let start = start_date
        .and_then(parse_day_text)
        .and_then(|day| day.and_hms_opt(0, 0, 0));
    let end = end_date
        .and_then(parse_day_text)
        .and_then(|day| day.and_hms_opt(23, 59, 59));
    (start, end)
}

// strptime("%Y-%m-%d"): a four-digit year, a one- or two-digit month and day, and a real calendar date.
pub(crate) fn parse_day_text(text: &str) -> Option<NaiveDate> {
    let mut parts = text.split('-');
    let year = parts.next()?;
    let month = parts.next()?;
    let day = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if year.len() != 4 || !year.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let year_number: i32 = year.parse().ok()?;
    if year_number == 0 {
        return None;
    }
    let month_value = short_number(month)?;
    let day_value = day_number(day)?;
    NaiveDate::from_ymd_opt(year_number, month_value, day_value)
}

fn short_number(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

// strptime's %d also takes one space before a single-digit day 1-9, and only that form.
fn day_number(text: &str) -> Option<u32> {
    let Some(rest) = text.strip_prefix(' ') else {
        return short_number(text);
    };
    if rest.len() != 1 {
        return None;
    }
    let digit: u32 = rest.parse().ok()?;
    (1..=9).contains(&digit).then_some(digit)
}
