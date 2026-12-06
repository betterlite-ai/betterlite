use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_core::duration::seconds::duration_in_seconds;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use chrono::{DateTime, TimeDelta, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::proxy_request_contracts::budget::BudgetNewRequest;

use super::error::CustomerCreateError;

pub struct BudgetContext<'context> {
    pub settings: &'context BudgetResetSettings,
    pub timezone: &'context TimeZoneDatabase,
    pub now: DateTime<Utc>,
}

#[derive(Debug)]
pub struct BudgetPlan {
    pub data: BTreeMap<String, JsonData>,
}

// new_budget_request: every non-null budget field except the key, a validated duration, and a reset offset when none was sent.
pub fn new_budget_request(
    budget: &BudgetNewRequest,
    context: &BudgetContext<'_>,
) -> Result<Option<BudgetPlan>, CustomerCreateError> {
    let mut data = budget_fields(budget)?;
    if data.is_empty() {
        return Ok(None);
    }
    let duration = budget.budget_duration.as_deref();
    validate_budget_duration(
        duration,
        StatusCode::BAD_REQUEST,
        context.settings,
        ResetClocks {
            reset_now: context.now,
            calendar_now: context.now,
            calendar_timezone: None,
        },
        context.timezone,
    )?;
    // the pinned Prisma client cannot bind model_max_budget to its Json column, so the insert answers 422
    if budget.model_max_budget.is_some() {
        return Err(CustomerCreateError::ModelMaxBudget);
    }
    if budget.budget_reset_at.is_none()
        && let Some(offset) = duration
    {
        data.insert("budget_reset_at".to_owned(), reset_value(offset, context)?);
    }
    Ok(Some(BudgetPlan { data }))
}

// The fields a customer budget carries: every non-null value, including zero amounts and an empty model map.
fn budget_fields(
    budget: &BudgetNewRequest,
) -> Result<BTreeMap<String, JsonData>, CustomerCreateError> {
    let mut data = BTreeMap::new();
    insert_optional(&mut data, "soft_budget", budget.soft_budget.as_ref())?;
    insert_optional(&mut data, "max_budget", budget.max_budget.as_ref())?;
    insert_optional(
        &mut data,
        "max_parallel_requests",
        budget.max_parallel_requests.as_ref(),
    )?;
    insert_optional(&mut data, "tpm_limit", budget.tpm_limit.as_ref())?;
    insert_optional(&mut data, "rpm_limit", budget.rpm_limit.as_ref())?;
    insert_optional(&mut data, "tpd_limit", budget.tpd_limit.as_ref())?;
    insert_optional(
        &mut data,
        "model_max_budget",
        budget.model_max_budget.as_ref(),
    )?;
    insert_optional(
        &mut data,
        "budget_duration",
        budget.budget_duration.as_ref(),
    )?;
    insert_optional(
        &mut data,
        "budget_reset_at",
        budget.budget_reset_at.as_ref(),
    )?;
    Ok(data)
}

// The customer budget stores utcnow plus the parsed offset, not a calendar-aligned reset.
fn reset_value(
    duration: &str,
    context: &BudgetContext<'_>,
) -> Result<JsonData, CustomerCreateError> {
    let seconds = duration_in_seconds(duration, context.now, None, context.timezone)?.seconds;
    let offset = TimeDelta::try_seconds(seconds).ok_or(CustomerCreateError::ResetOffset)?;
    let reset_at = context
        .now
        .checked_add_signed(offset)
        .ok_or(CustomerCreateError::ResetOffset)?;
    let timestamp = Timestamp::Naive(reset_at.naive_utc());
    let encoded = serde_json::to_value(timestamp).map_err(CustomerCreateError::Encoding)?;
    serde_json::from_value(encoded).map_err(CustomerCreateError::Encoding)
}

pub fn insert_optional<T>(
    data: &mut BTreeMap<String, JsonData>,
    name: &str,
    value: Option<&T>,
) -> Result<(), CustomerCreateError>
where
    T: serde::Serialize,
{
    let Some(present) = value else {
        return Ok(());
    };
    let encoded = serde_json::to_value(present).map_err(CustomerCreateError::Encoding)?;
    data.insert(
        name.to_owned(),
        serde_json::from_value(encoded).map_err(CustomerCreateError::Encoding)?,
    );
    Ok(())
}
