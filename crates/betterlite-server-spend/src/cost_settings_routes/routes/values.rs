use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;

use super::super::decode::DecodeError;
use super::super::decode::MarginAmount;

#[derive(Serialize)]
#[serde(untagged)]
enum MarginFloat {
    Percentage(f64),
    Fields(BTreeMap<String, f64>),
}

pub(super) fn discount_values(
    amounts: &BTreeMap<String, Decimal>,
) -> Result<JsonValue, DecodeError> {
    let mut floats = BTreeMap::new();
    for (provider, amount) in amounts {
        floats.insert(provider.clone(), decimal_float(*amount)?);
    }
    to_values(floats)
}

pub(super) fn margin_values(
    amounts: &BTreeMap<String, MarginAmount>,
) -> Result<JsonValue, DecodeError> {
    let mut floats = BTreeMap::new();
    for (provider, amount) in amounts {
        floats.insert(provider.clone(), margin_float(amount)?);
    }
    to_values(floats)
}

fn margin_float(amount: &MarginAmount) -> Result<MarginFloat, DecodeError> {
    match amount {
        MarginAmount::Percentage(percentage) => {
            Ok(MarginFloat::Percentage(decimal_float(*percentage)?))
        }
        MarginAmount::Fields(fields) => {
            let mut floats = BTreeMap::new();
            for (field, value) in fields {
                floats.insert(field.clone(), decimal_float(*value)?);
            }
            Ok(MarginFloat::Fields(floats))
        }
    }
}

fn decimal_float(amount: Decimal) -> Result<f64, DecodeError> {
    let Some(value) = amount.to_f64() else {
        return Err(DecodeError::Unrepresentable {
            message: format!("{amount} cannot be represented as a number"),
        });
    };
    Ok(value)
}

fn to_values<T>(values: T) -> Result<JsonValue, DecodeError>
where
    T: Serialize,
{
    match serde_json::to_value(values) {
        Ok(value) => Ok(value),
        Err(_) => Err(DecodeError::Unrepresentable {
            message: "the amounts cannot be stored as JSON".to_owned(),
        }),
    }
}
