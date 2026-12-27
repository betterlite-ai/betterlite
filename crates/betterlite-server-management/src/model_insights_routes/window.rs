use betterlite_db::model_usage_reads::UsageWindow;
use betterlite_models::savings_evidence::billed_at::iso::parse_date;
use chrono::{Datelike as _, Days, NaiveDate};

use super::error::ModelInsightsError;

// MODEL_INSIGHTS_MAX_RANGE_DAYS refuses a span of 365 days or more, and the default start sits 364 days back
const MAX_RANGE_DAYS: i64 = 365;
const DEFAULT_START_DAYS: u64 = 364;
const ISO_DATE: &str = "%Y-%m-%d";

// _resolve_window's dates: end_date is parsed first, each takes date.fromisoformat's forms, and an absent one takes its default
pub(crate) fn resolve(
    start_date: Option<&str>,
    end_date: Option<&str>,
    today: NaiveDate,
) -> Result<UsageWindow, ModelInsightsError> {
    let end = match end_date {
        Some(text) => parse_date(&text.chars().collect::<Vec<char>>())
            .ok_or(ModelInsightsError::DateFormat)?,
        None => today,
    };
    let start = match start_date {
        Some(text) => parse_date(&text.chars().collect::<Vec<char>>())
            .ok_or(ModelInsightsError::DateFormat)?,
        // Python's date subtraction raises OverflowError below year 1, which the proxy answers as an unhandled 500
        None => end
            .checked_sub_days(Days::new(DEFAULT_START_DAYS))
            .filter(|day| day.year() >= 1_i32)
            .ok_or(ModelInsightsError::StartBeforeYearOne)?,
    };
    if start > end || end.signed_duration_since(start).num_days() >= MAX_RANGE_DAYS {
        return Err(ModelInsightsError::Range);
    }
    Ok(UsageWindow {
        start: start.format(ISO_DATE).to_string(),
        end: end.format(ISO_DATE).to_string(),
    })
}
