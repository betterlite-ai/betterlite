use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;

use super::BODY;
use super::DICT_FLOAT;
use super::DecodeError;
use super::FLOAT;
use super::MarginAmount;
use super::NUMBER_TYPE_MESSAGE;
use super::ValidationIssue;
use super::field_loc;
use super::scalar::scalar_decimal;

pub(super) fn margin_amount(
    provider: &str,
    entry: &JsonValue,
) -> Result<MarginAmount, DecodeError> {
    match entry {
        JsonValue::Object(_) => margin_object(provider, entry),
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) => {
            margin_scalar(provider, entry)
        }
        JsonValue::Null | JsonValue::Array(_) => Err(DecodeError::Validation(vec![
            ValidationIssue {
                kind: "float_type",
                loc: field_loc(&[BODY, provider, FLOAT]),
                msg: NUMBER_TYPE_MESSAGE,
            },
            dict_branch_issue(provider),
        ])),
    }
}

fn margin_scalar(provider: &str, entry: &JsonValue) -> Result<MarginAmount, DecodeError> {
    let loc = field_loc(&[BODY, provider, FLOAT]);
    match scalar_decimal("Margin", provider, loc, entry) {
        Ok(amount) => Ok(MarginAmount::Percentage(amount)),
        Err(DecodeError::Validation(mut found)) => {
            found.push(dict_branch_issue(provider));
            Err(DecodeError::Validation(found))
        }
        Err(error) => Err(error),
    }
}

fn margin_object(provider: &str, entry: &JsonValue) -> Result<MarginAmount, DecodeError> {
    let JsonValue::Object(fields) = entry else {
        return Err(DecodeError::Validation(vec![ValidationIssue {
            kind: "float_type",
            loc: field_loc(&[BODY, provider, FLOAT]),
            msg: NUMBER_TYPE_MESSAGE,
        }]));
    };
    let mut amounts = BTreeMap::new();
    let mut issues = vec![ValidationIssue {
        kind: "float_type",
        loc: field_loc(&[BODY, provider, FLOAT]),
        msg: NUMBER_TYPE_MESSAGE,
    }];
    let mut unrepresentable = None;
    for (field, value) in fields {
        let loc = field_loc(&[BODY, provider, DICT_FLOAT, field]);
        match scalar_decimal("Margin", provider, loc, value) {
            Ok(amount) => {
                amounts.insert(field.clone(), amount);
            }
            Err(DecodeError::Validation(mut found)) => issues.append(&mut found),
            Err(error @ DecodeError::Unrepresentable { .. }) => unrepresentable = Some(error),
        }
    }
    if let Some(error) = unrepresentable {
        return Err(error);
    }
    if issues.len() > 1 {
        return Err(DecodeError::Validation(issues));
    }
    Ok(MarginAmount::Fields(amounts))
}

fn dict_branch_issue(provider: &str) -> ValidationIssue {
    ValidationIssue {
        kind: "dict_type",
        loc: field_loc(&[BODY, provider, DICT_FLOAT]),
        msg: "Input should be a valid dictionary",
    }
}
