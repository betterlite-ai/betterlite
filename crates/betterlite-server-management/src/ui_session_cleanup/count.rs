use std::collections::BTreeSet;
use std::num::TryFromIntError;

use betterlite_db::budget_permission_rows::JsonData;
use serde_json::Number;

#[derive(Debug, thiserror::Error)]
pub enum CountError {
    #[error("the delete response is not an object")]
    Response,
    #[error("failed_tokens is not iterable")]
    NotIterable,
    #[error("a failed token is not a hashable JSON value")]
    Unhashable,
    #[error("the deleted token count does not fit an integer")]
    Overflow(#[source] TryFromIntError),
}

// _get_deleted_token_count: response None and every absent count fall back to len(tokens), and failures subtract their distinct count
pub(super) fn deleted_token_count(
    tokens: &[String],
    response: &JsonData,
) -> Result<i64, CountError> {
    let fields = match response {
        JsonData::Null => return i64::try_from(tokens.len()).map_err(CountError::Overflow),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_) => {
            return Err(CountError::Response);
        }
        JsonData::Object(fields) => fields,
    };
    if let Some(count) = deleted_keys_count(fields.get("deleted_keys"))? {
        return Ok(count);
    }
    let present = fields.get("failed_tokens").filter(|value| match value {
        JsonData::Null => false,
        JsonData::Bool(flag) => *flag,
        JsonData::Number(number) => number
            .as_f64()
            .is_none_or(|magnitude| magnitude.abs() > 0.0_f64),
        JsonData::String(text) => !text.is_empty(),
        JsonData::Array(items) => !items.is_empty(),
        JsonData::Object(object) => !object.is_empty(),
    });
    let Some(failures) = present else {
        return i64::try_from(tokens.len()).map_err(CountError::Overflow);
    };
    let total = i64::try_from(tokens.len()).map_err(CountError::Overflow)?;
    let distinct = distinct_failure_count(failures)?;
    Ok(total.saturating_sub(distinct).max(0))
}

fn deleted_keys_count(deleted_keys: Option<&JsonData>) -> Result<Option<i64>, CountError> {
    let Some(value) = deleted_keys else {
        return Ok(None);
    };
    if let JsonData::Object(fields) = value {
        let Some(nested) = fields.get("deleted_keys") else {
            return Ok(None);
        };
        return count_value(nested);
    }
    count_value(value)
}

// the shapes LiteLLM reads as a count, at the top level and once under a deleted_keys dict
fn count_value(value: &JsonData) -> Result<Option<i64>, CountError> {
    if let JsonData::Array(items) = value {
        return i64::try_from(items.len())
            .map(Some)
            .map_err(CountError::Overflow);
    }
    if let JsonData::Bool(flag) = value {
        return Ok(Some(i64::from(*flag)));
    }
    if let JsonData::Number(number) = value {
        return Ok(number.as_i64());
    }
    Ok(None)
}

fn distinct_failure_count(failures: &JsonData) -> Result<i64, CountError> {
    match failures {
        JsonData::String(text) => {
            let chars: BTreeSet<char> = text.chars().collect();
            i64::try_from(chars.len()).map_err(CountError::Overflow)
        }
        JsonData::Array(items) => {
            let mut keys = BTreeSet::new();
            for item in items {
                let key = match item {
                    JsonData::Null => FailureKey::Null,
                    JsonData::Bool(flag) => {
                        FailureKey::Number(NumberKey::Integer(i64::from(*flag).to_string()))
                    }
                    JsonData::Number(number) => FailureKey::Number(number_key(number)),
                    JsonData::String(text) => FailureKey::Text(text.clone()),
                    JsonData::Array(_) | JsonData::Object(_) => return Err(CountError::Unhashable),
                };
                keys.insert(key);
            }
            i64::try_from(keys.len()).map_err(CountError::Overflow)
        }
        JsonData::Object(fields) => i64::try_from(fields.len()).map_err(CountError::Overflow),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Null => Err(CountError::NotIterable),
    }
}

// an integer text and an integral float that print the same exact digits are the same Python number
fn number_key(number: &Number) -> NumberKey {
    if let Some(value) = number.as_i64() {
        return NumberKey::Integer(value.to_string());
    }
    let text = number.to_string();
    if let Some(integer) = integer_text(&text) {
        return NumberKey::Integer(integer);
    }
    let Some(value) = number.as_f64() else {
        return NumberKey::Integer(text);
    };
    if value.is_finite()
        && value.trunc().to_bits() == value.to_bits()
        && let Some(integer) = integer_text(&format!("{value:.0}"))
    {
        return NumberKey::Integer(integer);
    }
    NumberKey::Float(value.to_bits())
}

fn integer_text(text: &str) -> Option<String> {
    let (negative, digits) = text
        .strip_prefix('-')
        .map_or((false, text), |digits| (true, digits));
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some("0".to_owned());
    }
    let sign = if negative { "-" } else { "" };
    Some(format!("{sign}{trimmed}"))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum FailureKey {
    Null,
    Text(String),
    Number(NumberKey),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NumberKey {
    Integer(String),
    Float(u64),
}
