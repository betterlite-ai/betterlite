use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use rust_decimal::prelude::FromPrimitive as _;

use crate::user_update::error::UserUpdateError;

const MODEL_BUDGET_TARGET: &str = "dict[str,float|BudgetConfig]";
const MODEL_BUDGET_KEYS: [&str; 6] = [
    "max_budget",
    "budget_duration",
    "tpm_limit",
    "rpm_limit",
    "budget_limit",
    "time_period",
];

// dict[str, float | BudgetConfig], with pydantic's lax number text and BudgetConfig's aliases.
pub(super) fn validate_model_max_budget(value: &JsonData) -> Result<(), UserUpdateError> {
    let JsonData::Object(entries) = value else {
        return Err(invalid_model_budget("model_max_budget"));
    };
    for (model, entry) in entries {
        validate_model_budget_entry(model, entry)?;
    }
    Ok(())
}

pub(super) fn normalize_model_budget(value: JsonData) -> JsonData {
    match value {
        JsonData::Null => JsonData::Object(BTreeMap::new()),
        other @ (JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_)
        | JsonData::Object(_)) => other,
    }
}

fn validate_model_budget_entry(model: &str, entry: &JsonData) -> Result<(), UserUpdateError> {
    match entry {
        JsonData::Number(number) => finite_number(number)
            .map(|_amount| ())
            .ok_or_else(|| invalid_model_budget(model)),
        JsonData::String(text) => finite_number_text(text)
            .map(|_amount| ())
            .ok_or_else(|| invalid_model_budget(model)),
        JsonData::Object(fields) => validate_budget_config(model, fields),
        JsonData::Null | JsonData::Bool(_) | JsonData::Array(_) => Err(invalid_model_budget(model)),
    }
}

fn validate_budget_config(
    model: &str,
    fields: &BTreeMap<String, JsonData>,
) -> Result<(), UserUpdateError> {
    for (key, value) in fields {
        if !MODEL_BUDGET_KEYS.contains(&key.as_str()) {
            continue;
        }
        let accepted = match (key.as_str(), value) {
            ("max_budget" | "budget_limit", JsonData::Null) => true,
            ("max_budget" | "budget_limit", JsonData::Number(number)) => {
                finite_number(number).is_some()
            }
            ("budget_duration" | "time_period", JsonData::Null | JsonData::String(_)) => true,
            ("tpm_limit" | "rpm_limit", JsonData::Null) => true,
            ("tpm_limit" | "rpm_limit", JsonData::Number(number)) => integer_of(number).is_some(),
            (
                "max_budget" | "budget_duration" | "tpm_limit" | "rpm_limit" | "budget_limit"
                | "time_period",
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::String(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            ) => false,
            (
                _,
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::String(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            ) => {
                continue;
            }
        };
        if !accepted {
            return Err(invalid_model_budget(model));
        }
    }
    Ok(())
}

fn finite_number(number: &serde_json::Number) -> Option<Decimal> {
    finite_number_text(&number.to_string())
}

fn finite_number_text(text: &str) -> Option<Decimal> {
    Decimal::from_scientific(text)
        .ok()
        .or_else(|| text.parse::<f64>().ok().and_then(Decimal::from_f64))
}

fn integer_of(number: &serde_json::Number) -> Option<i64> {
    if let Some(value) = number.as_i64() {
        return Some(value);
    }
    let value = number.as_f64()?;
    if value.fract() != 0.0_f64 {
        return None;
    }
    let decimal = Decimal::from_f64(value)?;
    let whole: i64 = decimal.try_into().ok()?;
    Some(whole)
}

fn invalid_model_budget(model: &str) -> UserUpdateError {
    UserUpdateError::http(
        400,
        &format!(
            "1 validation error for {MODEL_BUDGET_TARGET}\n  {model}\n    Input should be a valid number or BudgetConfig"
        ),
    )
}
