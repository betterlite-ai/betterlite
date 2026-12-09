use std::collections::BTreeMap;

use betterlite_core::duration::seconds::duration_in_seconds;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::windows::stored_budget_limit_windows;
use betterlite_server_management::proxy_request_contracts::key::ResetSpendRequest;
use chrono::{SecondsFormat, TimeDelta};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::key_spend_reset::error::KeySpendResetError;
use crate::key_spend_reset::ports::ResetClock;

// The windows one manual reset restarts, with the counter keys its valid durations name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvancedWindows {
    // the source hands Prisma json.dumps' text, which a Json column stores as a JSON string
    pub storage: String,
    pub durations: Vec<String>,
}

// _validate_reset_spend_value, in the order its checks raise.
pub fn validate_reset_value(
    reset_to: Decimal,
    current_spend: Decimal,
    key_max_budget: Option<Decimal>,
    budget_max_budget: Option<Decimal>,
) -> Result<(), KeySpendResetError> {
    if reset_to < Decimal::ZERO {
        return Err(KeySpendResetError::BadRequest {
            message: String::from("reset_to must be >= 0"),
        });
    }
    if reset_to > current_spend {
        return Err(KeySpendResetError::BadRequest {
            message: format!("reset_to ({reset_to}) must be <= current spend ({current_spend})"),
        });
    }
    let ceiling = match (key_max_budget, budget_max_budget) {
        (None, budget) => budget,
        (key, None) => key,
        (Some(key), Some(budget)) => Some(key.min(budget)),
    };
    if let Some(max_budget) = ceiling
        && reset_to > max_budget
    {
        return Err(KeySpendResetError::BadRequest {
            message: format!("reset_to ({reset_to}) must be <= budget ({max_budget})"),
        });
    }
    Ok(())
}

// ResetSpendRequest's before-validator runs on the decoded body, before the handler and its checks.
pub fn reset_request(body: &JsonData) -> Result<Decimal, KeySpendResetError> {
    // the contract reads the decoded JSON document, which JsonData also models, key for key
    let document = serde_json::to_value(body)?;
    ResetSpendRequest::from_value(&document)
        .map(|request| request.reset_to.0)
        .map_err(|error| KeySpendResetError::RequestValidation {
            message: error.to_string(),
        })
}

// _reset_key_budget_windows: every duration window floats from this moment; other windows stay as stored.
pub fn advance_windows(
    stored: Option<&JsonData>,
    clock: &dyn ResetClock,
    timezone: &TimeZoneDatabase,
) -> Result<Option<AdvancedWindows>, KeySpendResetError> {
    let mut windows: Vec<BTreeMap<String, JsonData>> = stored_budget_limit_windows(stored)?;
    if windows.is_empty() {
        return Ok(None);
    }
    let mut durations = Vec::new();
    for window in &mut windows {
        let Some(JsonData::String(configured)) = window.get("budget_duration") else {
            continue;
        };
        if configured.is_empty() {
            continue;
        }
        // the clone ends the read borrow before reset_at is inserted into the same map
        let duration = configured.clone();
        let now = clock.now();
        let budget = duration_in_seconds(duration.as_str(), now, None, timezone)?;
        let delta =
            TimeDelta::try_seconds(budget.seconds).ok_or(KeySpendResetError::WindowOverflow)?;
        let reset_at = now
            .checked_add_signed(delta)
            .ok_or(KeySpendResetError::WindowOverflow)?;
        let text = reset_at.to_rfc3339_opts(SecondsFormat::Micros, false);
        let _replaced = window.insert(String::from("reset_at"), JsonData::String(text));
        durations.push(duration);
    }
    let storage = serde_json::to_string(&windows)?;
    Ok(Some(AdvancedWindows { storage, durations }))
}
