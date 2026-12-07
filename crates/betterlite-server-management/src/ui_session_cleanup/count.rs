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
    let JsonData::Object(fields) = response else {
        return match response {
            JsonData::Null => token_length(tokens),
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_) => {
                Err(CountError::Response)
            }
        };
    };
    if let Some(count) = deleted_keys_count(fields.get("deleted_keys"))? {
        return Ok(count);
    }
    match fields.get("failed_tokens").filter(|value| truthy(value)) {
        Some(failures) => failed_token_count(tokens, failures),
        None => token_length(tokens),
    }
}

fn deleted_keys_count(deleted_keys: Option<&JsonData>) -> Result<Option<i64>, CountError> {
    let Some(deleted_keys) = deleted_keys else {
        return Ok(None);
    };
    match deleted_keys {
        JsonData::Array(items) => Ok(Some(
            i64::try_from(items.len()).map_err(CountError::Overflow)?,
        )),
        JsonData::Bool(value) => Ok(Some(i64::from(*value))),
        JsonData::Number(number) => Ok(number.as_i64()),
        JsonData::Object(fields) => nested_deleted_keys_count(fields.get("deleted_keys")),
        JsonData::Null | JsonData::String(_) => Ok(None),
    }
}

fn nested_deleted_keys_count(nested: Option<&JsonData>) -> Result<Option<i64>, CountError> {
    match nested {
        Some(JsonData::Array(items)) => Ok(Some(
            i64::try_from(items.len()).map_err(CountError::Overflow)?,
        )),
        Some(JsonData::Bool(value)) => Ok(Some(i64::from(*value))),
        Some(JsonData::Number(number)) => Ok(number.as_i64()),
        Some(JsonData::Null | JsonData::String(_) | JsonData::Object(_)) | None => Ok(None),
    }
}

fn failed_token_count(tokens: &[String], failures: &JsonData) -> Result<i64, CountError> {
    let total = token_length(tokens)?;
    Ok(total.saturating_sub(distinct_failure_count(failures)?))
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
                keys.insert(failure_key(item)?);
            }
            i64::try_from(keys.len()).map_err(CountError::Overflow)
        }
        JsonData::Object(fields) => i64::try_from(fields.len()).map_err(CountError::Overflow),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Null => Err(CountError::NotIterable),
    }
}

// set(failed_tokens): hashable JSON values, with Python's numeric equality so true, 1 and 1.0 are one element
fn failure_key(value: &JsonData) -> Result<FailureKey, CountError> {
    match value {
        JsonData::Null => Ok(FailureKey::Null),
        JsonData::Bool(value) => Ok(FailureKey::Number(NumberKey::Integer(
            i64::from(*value).to_string(),
        ))),
        JsonData::Number(number) => Ok(FailureKey::Number(number_key(number))),
        JsonData::String(text) => Ok(FailureKey::Text(text.clone())),
        JsonData::Array(_) | JsonData::Object(_) => Err(CountError::Unhashable),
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
    if value.is_finite() && value.trunc().to_bits() == value.to_bits() {
        if let Some(integer) = integer_text(&format!("{value:.0}")) {
            return NumberKey::Integer(integer);
        }
    }
    NumberKey::Float(value.to_bits())
}

fn integer_text(text: &str) -> Option<String> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some("0".to_owned());
    }
    let sign = if negative { "-" } else { "" };
    Some(format!("{sign}{trimmed}"))
}

fn truthy(value: &JsonData) -> bool {
    match value {
        JsonData::Null => false,
        JsonData::Bool(value) => *value,
        JsonData::Number(number) => number.as_f64().is_none_or(|value| value.abs() > 0.0),
        JsonData::String(text) => !text.is_empty(),
        JsonData::Array(items) => !items.is_empty(),
        JsonData::Object(fields) => !fields.is_empty(),
    }
}

fn token_length(tokens: &[String]) -> Result<i64, CountError> {
    i64::try_from(tokens.len()).map_err(CountError::Overflow)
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
