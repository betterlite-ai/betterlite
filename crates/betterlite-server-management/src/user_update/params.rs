use axum::http::StatusCode;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::user_update::Settings;
use betterlite_core::budget_reset::{ResetClocks, compute_budget_reset_at};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_base::management_guards::amounts::{
    Amount as GuardAmount, validate_finite_spend,
};
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use betterlite_server_base::management_guards::metadata::METADATA_FIELDS;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;

use self::model_budget::{normalize_model_budget, validate_model_max_budget};
use crate::key_patch_fields::Row;
use crate::key_policy_fields::{microsecond_precision, zulu_datetime};
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::error::UserUpdateError;

mod dump;
mod model_budget;

pub use self::dump::{request_dump, request_projection};

pub struct ParamsClock<'clock> {
    pub now: DateTime<Utc>,
    pub reset: &'clock BudgetResetSettings,
    pub database: &'clock TimeZoneDatabase,
}

// _update_internal_user_params: the caller-visible patch, with every dropped value and default resolved.
pub fn prepare_params(
    request: &UpdateUserRequest,
    settings: &Settings,
    clock: &ParamsClock<'_>,
) -> Result<Row, UserUpdateError> {
    let data = request_dump(request)?;
    let mut values = Row::new();
    for (field, value) in data {
        match field.as_str() {
            "max_budget" | "budget_duration" => {
                if sent_field(request, &field) {
                    values.insert(field, value);
                }
            }
            "model_max_budget" => {
                if request.fields.base.model_max_budget.is_some() {
                    // the adapter validates `{} if v is None else v`, then the original value is stored
                    if !matches!(value, JsonData::Null) {
                        validate_model_max_budget(&value)?;
                    }
                    values.insert(field, normalize_model_budget(value));
                }
            }
            _ => {
                // false, 0 and "" survive; only null, [] and {} are dropped
                if !is_empty_like(&value) && !METADATA_FIELDS.contains(&field.as_str()) {
                    values.insert(field, value);
                }
            }
        }
    }
    apply_explicit_duration(&mut values, clock)?;
    let role = request.fields.user_role.map(|role| role.to_string());
    settings.apply_update_defaults(&mut values, role.as_deref(), |duration| {
        default_reset_at(duration, clock)
    })?;
    Ok(values)
}

// pydantic's model_fields_set for the fields the update helpers inspect.
#[must_use]
pub fn sent_field(request: &UpdateUserRequest, field: &str) -> bool {
    if request.fields.supplied.contains(field) {
        return true;
    }
    match field {
        "budget_duration" => request.fields.base.budget_duration.is_some(),
        "model_max_budget" => request.fields.base.model_max_budget.is_some(),
        "object_permission" => request.fields.base.object_permission.is_some(),
        _ => false,
    }
}

// _clears_object_permission: only a sent null or a sent model whose exclude_unset/exclude_none dump is empty.
#[must_use]
pub fn clears_object_permission(request: &UpdateUserRequest) -> bool {
    if request.fields.base.object_permission.is_none() {
        return false;
    }
    match request
        .fields
        .base
        .object_permission
        .as_ref()
        .and_then(Option::as_ref)
    {
        None => true,
        Some(permission) => to_object(permission)
            .is_ok_and(|fields| fields.values().all(|value| matches!(value, JsonData::Null))),
    }
}

// validate_finite_spend(non_default_values.get("spend")) over the raw patch value.
pub fn check_finite_spend(values: &Row) -> Result<(), UserUpdateError> {
    let amount = match values.get("spend") {
        Some(JsonData::Number(number)) => guard_amount(number),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::String(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    };
    Ok(validate_finite_spend(amount)?)
}

fn guard_amount(number: &serde_json::Number) -> Option<GuardAmount> {
    let text = number.to_string();
    match Decimal::from_scientific(&text) {
        Ok(decimal) => Some(GuardAmount::Finite(decimal)),
        Err(_) => parse_unbounded(&text),
    }
}

// A JSON number no Decimal holds is still one Python parsed into a float, where overflow is infinity.
fn parse_unbounded(text: &str) -> Option<GuardAmount> {
    match text.parse::<f64>() {
        Ok(value) if value.is_nan() => Some(GuardAmount::Nan),
        Ok(value) if value == f64::INFINITY => Some(GuardAmount::PositiveInfinity),
        Ok(value) if value == f64::NEG_INFINITY => Some(GuardAmount::NegativeInfinity),
        Ok(value) => Decimal::from_f64(value).map(GuardAmount::Finite),
        Err(_) => None,
    }
}

const fn is_empty_like(value: &JsonData) -> bool {
    match value {
        JsonData::Null => true,
        JsonData::Array(items) => items.is_empty(),
        JsonData::Object(fields) => fields.is_empty(),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) => false,
    }
}

fn apply_explicit_duration(
    values: &mut Row,
    clock: &ParamsClock<'_>,
) -> Result<(), UserUpdateError> {
    let Some(value) = values.get("budget_duration").cloned() else {
        return Ok(());
    };
    let duration = match &value {
        JsonData::String(spec) => Some(spec.as_str()),
        JsonData::Null => None,
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => None,
    };
    validate_budget_duration(
        duration,
        StatusCode::BAD_REQUEST,
        clock.reset,
        reset_clocks(clock),
        clock.database,
    )?;
    let reset = match duration {
        Some(spec) => reset_at(spec, clock)?,
        None => JsonData::Null,
    };
    values.insert("budget_reset_at".to_owned(), reset);
    Ok(())
}

fn default_reset_at(duration: &str, clock: &ParamsClock<'_>) -> Result<JsonData, UserUpdateError> {
    // the default duration skips the explicit-field validator, as the source does
    reset_at(duration, clock).map_err(|error| UserUpdateError::Plain(error.to_string()))
}

fn reset_at(spec: &str, clock: &ParamsClock<'_>) -> Result<JsonData, UserUpdateError> {
    let reset = compute_budget_reset_at(spec, clock.reset, clock.now, clock.database)
        .map_err(|error| UserUpdateError::Plain(error.to_string()))?;
    Ok(JsonData::String(zulu_datetime(microsecond_precision(
        reset.instant,
    ))))
}

const fn reset_clocks(clock: &ParamsClock<'_>) -> ResetClocks<'static> {
    ResetClocks {
        reset_now: clock.now,
        calendar_now: clock.now,
        calendar_timezone: None,
    }
}
