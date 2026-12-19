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

use super::info::{KeyInfoContext, KeyInfoError, resolved_model_max_budget};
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
        JsonData::Number(number) => {
            let text = number.to_string();
            amount_from_text(&text).or_else(|| text.parse::<f64>().ok().and_then(Decimal::from_f64))
        }
        JsonData::String(text) => {
            let trimmed = text.trim();
            amount_from_text(trimmed)
                .or_else(|| trimmed.parse::<f64>().ok().and_then(Decimal::from_f64))
        }
        JsonData::Null | JsonData::Array(_) | JsonData::Object(_) => None,
    }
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
    W: KeySpend + Sync,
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
    counter: &W,
    limits: Option<&JsonData>,
    key_hash: &str,
    at: DateTime<Utc>,
    clock: &(dyn DurationParser + Sync),
) -> Result<Option<BTreeMap<String, JsonData>>, UsageError>
where
    W: KeySpend + Sync,
{
    let windows = stored_budget_limit_windows(limits).map_err(UsageError::Windows)?;
    if windows.is_empty() {
        return Ok(None);
    }
    // asyncio.gather keeps the input order; a duplicate duration takes the last result
    let reads = windows
        .iter()
        .map(|window| budget_window_usage(counter, window, key_hash, at, clock))
        .collect::<Vec<_>>();
    let mut usage = BTreeMap::new();
    for result in join_all(reads).await {
        let Some((duration, entry)) = result? else {
            continue;
        };
        usage.insert(duration, entry);
    }
    Ok(Some(usage))
}

// LiteLLM reports float amounts even when the counter is empty or the limit is integral.
fn usage_amount(amount: Decimal) -> Decimal {
    let mut value = amount.normalize();
    if value.scale() == 0 {
        value.rescale(1);
    }
    value
}

fn usage_entry(current: Decimal) -> Result<JsonData, UsageError> {
    let rounded = usage_amount(current.round_dp(SPEND_DECIMAL_PLACES));
    let text = rounded.to_string();
    let number = Number::from_str(&text).map_err(|_error| UsageError::Amount { value: text })?;
    let mut entry = BTreeMap::new();
    entry.insert(String::from("current_spend"), JsonData::Number(number));
    Ok(JsonData::Object(entry))
}

// per-model usage needs a real token hash; window usage keeps LiteLLM's "None" fallback hash
pub(super) async fn attach_usage<W>(
    spend: &W,
    info: &mut BTreeMap<String, JsonData>,
    api_key_hash: Option<&str>,
    limits_hash: Option<&str>,
    context: &KeyInfoContext<'_>,
) -> Result<(), KeyInfoError>
where
    W: KeySpend + Sync,
{
    let model_max_budget = resolved_model_max_budget(info)?;
    if let (Some(budgets), Some(hash)) = (&model_max_budget, api_key_hash)
        && !budgets.is_empty()
    {
        let mut usage = spend.model_spend(hash, budgets).await?;
        for entry in usage.values_mut() {
            entry.current_spend = usage_amount(entry.current_spend);
            entry.budget_limit = entry.budget_limit.map(usage_amount);
        }
        let text = serde_json::to_string(&usage).map_err(KeyInfoError::Row)?;
        let usage_json = serde_json::from_str(&text).map_err(KeyInfoError::Row)?;
        info.insert(String::from("model_max_budget_usage"), usage_json);
    }
    if let Some(hash) = limits_hash
        && let Some(usage) = build_budget_limits_usage(
            spend,
            info.get("budget_limits"),
            hash,
            context.now,
            context.durations,
        )
        .await?
    {
        info.insert(String::from("budget_limits_usage"), JsonData::Object(usage));
    }
    Ok(())
}
