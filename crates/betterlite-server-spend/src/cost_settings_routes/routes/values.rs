use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;

use super::super::decode::CostManagementBody;
use super::super::decode::DecodeError;
use super::super::decode::MarginAmount;

#[derive(Serialize)]
#[serde(untagged)]
enum MarginFloat {
    Percentage(f64),
    Fields(BTreeMap<String, f64>),
}

pub(super) fn stored_values(managed: &CostManagementBody) -> Result<JsonValue, DecodeError> {
    match managed {
        CostManagementBody::Discount(amounts) => {
            let mut floats = BTreeMap::new();
            for (provider, amount) in amounts {
                floats.insert(provider.clone(), decimal_float(*amount)?);
            }
            to_values(floats)
        }
        CostManagementBody::Margin(amounts) => {
            let mut floats = BTreeMap::new();
            for (provider, amount) in amounts {
                floats.insert(provider.clone(), margin_float(amount)?);
            }
            to_values(floats)
        }
        CostManagementBody::BlockUnpriced { enabled } => Ok(JsonValue::Bool(*enabled)),
    }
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
    amount.to_f64().ok_or_else(|| DecodeError::Unrepresentable {
        message: format!("{amount} cannot be represented as a number"),
    })
}

fn to_values<T>(values: T) -> Result<JsonValue, DecodeError>
where
    T: Serialize,
{
    serde_json::to_value(values).map_or_else(
        |_| {
            Err(DecodeError::Unrepresentable {
                message: "the amounts cannot be stored as JSON".to_owned(),
            })
        },
        Ok,
    )
}
