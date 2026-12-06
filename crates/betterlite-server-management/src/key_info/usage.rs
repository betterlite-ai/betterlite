use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_auth::budget_primitives::window::coerce_window;
use betterlite_auth::budget_primitives::window_start::{DurationParser, budget_window_start};
use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::windows::stored_budget_limit_windows;
use chrono::{DateTime, Utc};
use futures_util::future::join_all;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;
use serde_json::Number;

use super::spend::{KeySpend, WindowSpendRequest};

const SPEND_DECIMAL_PLACES: u32 = 4;

#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error("the stored budget windows could not be read")]
    Windows(#[source] DecodeError),
    #[error("the spend counter read failed")]
    Spend(#[source] super::spend::KeySpendError),
    #[error("the spend amount {value} is not a JSON number")]
    Amount { value: String },
}

// _window_max_budget: an int, float or float-parseable string; a bool counts as 0 or 1
#[must_use]
pub fn window_max_budget(window: &BTreeMap<String, JsonData>) -> Option<Decimal> {
    match window.get("max_budget")? {
        JsonData::Bool(flag) => Some(Decimal::from(u8::from(*flag))),
        JsonData::Number(number) => parse_amount(&number.to_string()),
        JsonData::String(text) => parse_amount(text.trim()),
        JsonData::Null | JsonData::Array(_) | JsonData::Object(_) => None,
    }
}

// float() reads the plain decimal form first, then every exponent spelling Rust's parser accepts
fn parse_amount(text: &str) -> Option<Decimal> {
    amount_from_text(text).or_else(|| text.parse::<f64>().ok().and_then(Decimal::from_f64))
}

// _budget_window_usage: one window's counter read, keyed by the duration the response uses
pub async fn budget_window_usage<W>(
    spend: &W,
    window: &BTreeMap<String, JsonData>,
    api_key_hash: &str,
    now: DateTime<Utc>,
    durations: &(dyn DurationParser + Sync),
) -> Result<Option<(String, JsonData)>, UsageError>
where
    W: KeySpend,
{
    let Some(JsonData::String(duration)) = window.get("budget_duration") else {
        return Ok(None);
    };
    if duration.is_empty() {
        return Ok(None);
    }
    let start = budget_window_start(
        &coerce_window(&JsonData::Object(window.clone())),
        now,
        durations,
    );
    let request = WindowSpendRequest {
        counter_key: format!("spend:key:{api_key_hash}:window:{duration}"),
        fallback_spend: Decimal::ZERO,
        max_budget: window_max_budget(window),
        entity_id: api_key_hash,
        duration,
        start: start.map(Timestamp::Aware),
    };
    let current = spend
        .window_spend(request)
        .await
        .map_err(UsageError::Spend)?;
    Ok(Some((duration.clone(), usage_entry(current)?)))
}

// _build_budget_limits_usage: absent windows omit the field, present windows run one read each
pub async fn build_budget_limits_usage<W>(
    spend: &W,
    budget_limits: Option<&JsonData>,
    api_key_hash: &str,
    now: DateTime<Utc>,
    durations: &(dyn DurationParser + Sync),
) -> Result<Option<BTreeMap<String, JsonData>>, UsageError>
where
    W: KeySpend,
{
    let windows = stored_budget_limit_windows(budget_limits).map_err(UsageError::Windows)?;
    if windows.is_empty() {
        return Ok(None);
    }
    // asyncio.gather keeps the input order; a duplicate duration takes the last result
    let reads = windows
        .iter()
        .map(|window| budget_window_usage(spend, window, api_key_hash, now, durations))
        .collect::<Vec<_>>();
    let results = join_all(reads).await;
    let mut usage = BTreeMap::new();
    for result in results {
        let Some((duration, entry)) = result? else {
            continue;
        };
        usage.insert(duration, entry);
    }
    Ok(Some(usage))
}

fn usage_entry(current: Decimal) -> Result<JsonData, UsageError> {
    let rounded = current.round_dp(SPEND_DECIMAL_PLACES);
    let text = rounded.to_string();
    let number = Number::from_str(&text).map_err(|_error| UsageError::Amount { value: text })?;
    Ok(JsonData::Number(number))
}
