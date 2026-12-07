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

pub struct BudgetResetClock<'clock> {
    pub now: DateTime<Utc>,
    pub settings: &'clock BudgetResetSettings,
    pub database: &'clock TimeZoneDatabase,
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

fn reset_value(duration: &str, clock: &BudgetResetClock<'_>) -> Result<JsonData, BudgetApiError> {
    let reset = compute_budget_reset_at(duration, clock.settings, clock.now, clock.database)?;
    Ok(JsonData::String(zulu_datetime(microsecond_precision(
        reset.instant,
    ))))
}

#[derive(Clone, Copy)]
pub enum ValuesMode {
    Create,
    Update,
}

// create stores the set fields, update the supplied ones; only the reset and actor rules differ.
pub fn values_for(
    mode: ValuesMode,
    request: &BudgetNewRequest,
    clock: &BudgetResetClock<'_>,
    actor: &str,
) -> Result<BTreeMap<String, JsonData>, BudgetApiError> {
    let mut values = BTreeMap::new();
    match mode {
        ValuesMode::Create => {
            for field in BUDGET_FIELDS {
                if let Some(value) = present_value(field, request) {
                    values.insert(field.to_owned(), value);
                }
            }
            values.insert(
                String::from("created_by"),
                JsonData::String(actor.to_owned()),
            );
        }
        ValuesMode::Update => {
            for field in BUDGET_FIELDS {
                if request.supplied.contains(field) {
                    values.insert(
                        field.to_owned(),
                        present_value(field, request).unwrap_or(JsonData::Null),
                    );
                }
            }
        }
    }
    apply_reset_rules(mode, request, clock, &mut values)?;
    values.insert(
        String::from("updated_by"),
        JsonData::String(actor.to_owned()),
    );
    Ok(values)
}

// The reset field each mode writes: create derives it when absent, update follows the patch.
fn apply_reset_rules(
    mode: ValuesMode,
    request: &BudgetNewRequest,
    clock: &BudgetResetClock<'_>,
    values: &mut BTreeMap<String, JsonData>,
) -> Result<(), BudgetApiError> {
    match mode {
        ValuesMode::Create => {
            if request.budget_reset_at.is_none()
                && let Some(duration) = request.budget_duration.as_deref()
            {
                values.insert(BUDGET_RESET_AT.to_owned(), reset_value(duration, clock)?);
            }
        }
        ValuesMode::Update => {
            if !request.supplied.contains(BUDGET_RESET_AT) {
                match request.budget_duration.as_deref() {
                    Some(duration) => {
                        values.insert(BUDGET_RESET_AT.to_owned(), reset_value(duration, clock)?);
                    }
                    None if request.supplied.contains("budget_duration") => {
                        values.insert(BUDGET_RESET_AT.to_owned(), JsonData::Null);
                    }
                    None => {}
                }
            }
        }
    }
    Ok(())
}
