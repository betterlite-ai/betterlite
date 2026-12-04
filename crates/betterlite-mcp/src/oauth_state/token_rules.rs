mod tests;

use std::collections::BTreeMap;

use betterlite_db::mcp_stored_contracts::JsonValue;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;
use subtle::ConstantTimeEq as _;
use thiserror::Error;

pub mod response;

const SCIENTIFIC_LOW: f64 = 1e-4;
const SCIENTIFIC_HIGH: f64 = 1e16;

#[derive(Debug, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct TokenValidationFailure {
    pub server_id: String,
    pub field: String,
    pub message: String,
}

pub struct TokenValidationInput<'response> {
    pub access_token: Option<&'response SecretString>,
    pub refresh_token: Option<&'response SecretString>,
    pub id_token: Option<&'response SecretString>,
    pub token_type: Option<&'response str>,
    pub scope: Option<&'response str>,
    pub expires_in: Option<TokenValidationValue<'response>>,
    pub extensions: &'response BTreeMap<String, JsonValue>,
}

#[derive(Clone, Copy)]
pub enum TokenValidationValue<'value> {
    Text(&'value str),
    Number(&'value Number),
    Bool(bool),
}

pub fn validate_token_response(
    token_response: &TokenValidationInput<'_>,
    rules: &BTreeMap<String, JsonValue>,
    server_id: &str,
) -> Result<(), TokenValidationFailure> {
    for (key, expected) in rules {
        validate_rule(token_response, key, expected, server_id)?;
    }
    Ok(())
}

fn validate_rule(
    input: &TokenValidationInput<'_>,
    key: &str,
    expected: &JsonValue,
    server_id: &str,
) -> Result<(), TokenValidationFailure> {
    let Some(actual) = token_field(input, key) else {
        if matches!(key, "access_token" | "refresh_token" | "id_token") {
            let message =
                format!("OAuth token rejected: '{key}' = '[REDACTED]', expected '[REDACTED]'");
            return Err(TokenValidationFailure {
                server_id: server_id.to_owned(),
                field: key.to_owned(),
                message,
            });
        }
        let message = format!("OAuth token rejected: required field '{key}' is absent");
        return Err(TokenValidationFailure {
            server_id: server_id.to_owned(),
            field: key.to_owned(),
            message,
        });
    };
    compare_rule(key, actual, expected, server_id)
}

fn compare_rule(
    key: &str,
    actual: RuleValue<'_>,
    expected: &JsonValue,
    server_id: &str,
) -> Result<(), TokenValidationFailure> {
    match actual {
        RuleValue::Secret(secret) => {
            let expected_text = comparison_text(expected);
            if bool::from(
                secret
                    .expose_secret()
                    .as_bytes()
                    .ct_eq(expected_text.as_bytes()),
            ) {
                return Ok(());
            }
            let message =
                format!("OAuth token rejected: '{key}' = '[REDACTED]', expected '[REDACTED]'");
            Err(TokenValidationFailure {
                server_id: server_id.to_owned(),
                field: key.to_owned(),
                message,
            })
        }
        RuleValue::Text(_) | RuleValue::Typed(_) | RuleValue::Json(_)
            if actual.text(&TextMode::Comparison) == comparison_text(expected) =>
        {
            Ok(())
        }
        RuleValue::Text(_) | RuleValue::Typed(_) | RuleValue::Json(_) => {
            let message = format!(
                "OAuth token rejected: '{key}' = '{}', expected '{}'",
                actual.text(&TextMode::Diagnostic),
                json_value_text(expected)
            );
            Err(TokenValidationFailure {
                server_id: server_id.to_owned(),
                field: key.to_owned(),
                message,
            })
        }
    }
}

fn token_field<'value>(
    input: &TokenValidationInput<'value>,
    key: &str,
) -> Option<RuleValue<'value>> {
    match key {
        "access_token" => input.access_token.map(RuleValue::Secret),
        "refresh_token" => input.refresh_token.map(RuleValue::Secret),
        "id_token" => input.id_token.map(RuleValue::Secret),
        "token_type" => input.token_type.map(RuleValue::Text),
        "scope" => input.scope.map(RuleValue::Text),
        "expires_in" => input.expires_in.map(RuleValue::Typed),
        _ => extension_field(input.extensions, key).map(RuleValue::Json),
    }
}

// A top-level key is tried whole first; dot walking is for provider extensions only.
fn extension_field<'value>(
    extensions: &'value BTreeMap<String, JsonValue>,
    key: &str,
) -> Option<&'value JsonValue> {
    match extensions.get(key) {
        Some(JsonValue::Null) | None => walk_dot_path(extensions, key),
        Some(value) => Some(value),
    }
}

fn walk_dot_path<'value>(
    extensions: &'value BTreeMap<String, JsonValue>,
    key: &str,
) -> Option<&'value JsonValue> {
    if !key.contains('.') {
        return None;
    }
    let mut parts = key.split('.');
    let first = parts.next()?;
    let mut current = extensions.get(first)?;
    for part in parts {
        let JsonValue::Object(fields) = current else {
            return None;
        };
        current = fields.get(part)?;
    }
    match current {
        JsonValue::Null => None,
        JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => Some(current),
    }
}

enum RuleValue<'value> {
    Secret(&'value SecretString),
    Text(&'value str),
    Typed(TokenValidationValue<'value>),
    Json(&'value JsonValue),
}

enum TextMode {
    Diagnostic,
    Comparison,
}

impl RuleValue<'_> {
    fn text(&self, mode: &TextMode) -> String {
        match self {
            Self::Secret(secret) => match mode {
                TextMode::Diagnostic => "[REDACTED]".to_owned(),
                TextMode::Comparison => secret.expose_secret().to_owned(),
            },
            Self::Text(text) | Self::Typed(TokenValidationValue::Text(text)) => (*text).to_owned(),
            Self::Typed(TokenValidationValue::Number(number)) => number_text(number),
            Self::Typed(TokenValidationValue::Bool(flag)) => match mode {
                TextMode::Diagnostic => if *flag { "True" } else { "False" }.to_owned(),
                TextMode::Comparison => flag.to_string(),
            },
            Self::Json(value) => match mode {
                TextMode::Diagnostic => json_value_text(value),
                TextMode::Comparison => comparison_text(value),
            },
        }
    }
}

fn comparison_text(value: &JsonValue) -> String {
    if let JsonValue::Bool(flag) = value {
        return flag.to_string();
    }
    json_value_text(value)
}

// Python's str() of a JSON value: booleans and null in their Python spelling, numbers via the float repr.
fn json_value_text(value: &JsonValue) -> String {
    match value {
        JsonValue::Bool(flag) => if *flag { "True" } else { "False" }.to_owned(),
        JsonValue::Number(number) => number_text(number),
        JsonValue::String(text) => text.clone(),
        JsonValue::Null => "None".to_owned(),
        JsonValue::Array(_) | JsonValue::Object(_) => {
            serde_json::to_string(value).unwrap_or_default()
        }
    }
}

fn number_text(number: &Number) -> String {
    let literal = number.to_string();
    if !literal.contains(['.', 'e', 'E']) {
        return match literal.parse::<i64>() {
            Ok(value) => value.to_string(),
            Err(_error) => literal,
        };
    }
    let Ok(value) = literal.parse::<f64>() else {
        return literal;
    };
    float_text(value)
}

fn float_text(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    let magnitude = value.abs();
    if magnitude != 0.0_f64 && !(SCIENTIFIC_LOW..SCIENTIFIC_HIGH).contains(&magnitude) {
        return exponent_text(value);
    }
    let text = value.to_string();
    if text.contains('.') {
        text
    } else {
        format!("{text}.0")
    }
}

fn exponent_text(value: f64) -> String {
    let scientific = format!("{value:e}");
    let Some((mantissa, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let sign = if exponent.starts_with('-') { '-' } else { '+' };
    let digits = exponent.trim_start_matches(['-', '+']);
    let padded = if digits.len() < 2 {
        format!("0{digits}")
    } else {
        digits.to_owned()
    };
    format!("{mantissa}e{sign}{padded}")
}
