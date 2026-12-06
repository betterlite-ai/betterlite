use std::collections::BTreeMap;
use std::str::FromStr as _;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::key_policy_fields::{microsecond_precision, zulu_datetime};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::budget_api::error::BudgetApiError;

// The declaration order the model gives its fields.
pub const BUDGET_FIELDS: [&str; 10] = [
    "budget_id",
    "max_budget",
    "soft_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "budget_duration",
    "model_max_budget",
    "budget_reset_at",
];

pub const BUDGET_RESET_AT: &str = "budget_reset_at";

pub struct BudgetResetClock<'a> {
    pub now: DateTime<Utc>,
    pub settings: &'a BudgetResetSettings,
    pub database: &'a TimeZoneDatabase,
}

#[must_use]
pub fn amount_value(amount: Decimal) -> JsonData {
    let Ok(number) = Number::from_str(&amount.normalize().to_string()) else {
        return JsonData::Null;
    };
    JsonData::Number(number)
}

// pydantic's model_dump value for one request field: absent and explicit null are both None here.
#[must_use]
pub fn present_value(field: &str, request: &BudgetNewRequest) -> Option<JsonData> {
    match field {
        "budget_id" => request
            .budget_id
            .as_ref()
            .map(|budget_id| JsonData::String(budget_id.clone())),
        "max_budget" => request.max_budget.map(|amount| amount_value(amount.0)),
        "soft_budget" => request.soft_budget.map(|amount| amount_value(amount.0)),
        "max_parallel_requests" => request
            .max_parallel_requests
            .map(|limit| JsonData::Number(Number::from(limit))),
        "tpm_limit" => request
            .tpm_limit
            .map(|limit| JsonData::Number(Number::from(limit))),
        "rpm_limit" => request
            .rpm_limit
            .map(|limit| JsonData::Number(Number::from(limit))),
        "tpd_limit" => request
            .tpd_limit
            .map(|limit| JsonData::Number(Number::from(limit))),
        "budget_duration" => request
            .budget_duration
            .as_ref()
            .map(|duration| JsonData::String(duration.clone())),
        "model_max_budget" => request
            .model_max_budget
            .as_ref()
            .map(|payload| JsonData::Object(payload.0.clone())),
        BUDGET_RESET_AT => request.budget_reset_at.map(|timestamp| {
            JsonData::String(zulu_datetime(microsecond_precision(timestamp.utc())))
        }),
        _ => None,
    }
}

// create runs model_dump(exclude_none=True), so only set fields are inserted, zeros and empty maps included.
//
// LiteLLM passes jsonify_object's text to Prisma, and Prisma parses it into the Json column, so the stored
// model_max_budget is the mapping itself; betterlite writes that mapping to the jsonb column unchanged.
pub fn create_values(
    request: &BudgetNewRequest,
    clock: &BudgetResetClock<'_>,
    actor: &str,
) -> Result<BTreeMap<String, JsonData>, BudgetApiError> {
    let mut values = BTreeMap::new();
    for field in BUDGET_FIELDS {
        if let Some(value) = present_value(field, request) {
            values.insert(field.to_owned(), value);
        }
    }
    if request.budget_reset_at.is_none()
        && let Some(duration) = request.budget_duration.as_deref()
    {
        let reset = compute_budget_reset_at(duration, clock.settings, clock.now, clock.database)?;
        values.insert(
            BUDGET_RESET_AT.to_owned(),
            JsonData::String(zulu_datetime(microsecond_precision(reset.instant))),
        );
    }
    values.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
    values.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    Ok(values)
}

// update runs model_dump(exclude_unset=True), so every key the body carried is written, null included.
pub fn update_values(
    request: &BudgetNewRequest,
    clock: &BudgetResetClock<'_>,
    actor: &str,
) -> Result<BTreeMap<String, JsonData>, BudgetApiError> {
    let mut values = BTreeMap::new();
    for field in BUDGET_FIELDS {
        if request.supplied.contains(field) {
            let value = present_value(field, request).unwrap_or(JsonData::Null);
            values.insert(field.to_owned(), value);
        }
    }
    let reset_supplied = request.supplied.contains(BUDGET_RESET_AT);
    let duration_supplied = request.supplied.contains("budget_duration");
    if let (Some(duration), false) = (request.budget_duration.as_deref(), reset_supplied) {
        let reset = compute_budget_reset_at(duration, clock.settings, clock.now, clock.database)?;
        values.insert(
            BUDGET_RESET_AT.to_owned(),
            JsonData::String(zulu_datetime(microsecond_precision(reset.instant))),
        );
    } else if duration_supplied && request.budget_duration.is_none() && !reset_supplied {
        values.insert(BUDGET_RESET_AT.to_owned(), JsonData::Null);
    }
    values.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    Ok(values)
}
