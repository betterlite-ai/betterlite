use betterlite_config::sections::settings::JsonValue;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use rust_decimal::Decimal;

use super::DecodeError;
use super::LocPart;
use super::NUMBER_TYPE_MESSAGE;
use super::ValidationIssue;

const NUMBER_PARSING_MESSAGE: &str =
    "Input should be a valid number, unable to parse string as a number";

pub(super) fn scalar_decimal(
    label: &str,
    provider: &str,
    loc: Vec<LocPart>,
    entry: &JsonValue,
) -> Result<Decimal, DecodeError> {
    match entry {
        JsonValue::Bool(flag) => Ok(if *flag { Decimal::ONE } else { Decimal::ZERO }),
        JsonValue::Number(number) => match parse_decimal_lexeme(&number.to_string()) {
            Ok(amount) => Ok(amount),
            Err(_) => Err(unrepresentable(label, provider)),
        },
        JsonValue::String(text) => numeric_text(label, provider, loc, text),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => {
            Err(DecodeError::Validation(vec![ValidationIssue {
                kind: "float_type",
                loc,
                msg: NUMBER_TYPE_MESSAGE,
            }]))
        }
    }
}

fn numeric_text(
    label: &str,
    provider: &str,
    loc: Vec<LocPart>,
    text: &str,
) -> Result<Decimal, DecodeError> {
    let trimmed = text.trim();
    let stripped = strip_digit_separators(trimmed);
    if let Some(amount) = stripped
        .as_deref()
        .map(normalized_number)
        .and_then(|number| parse_decimal_lexeme(&number).ok())
    {
        return Ok(amount);
    }
    if stripped.as_deref().is_some_and(float_lexeme_shaped) {
        return Err(unrepresentable(label, provider));
    }
    Err(DecodeError::Validation(vec![ValidationIssue {
        kind: "float_parsing",
        loc,
        msg: NUMBER_PARSING_MESSAGE,
    }]))
}

// Python's float() accepts one underscore between digits, so Pydantic's numeric strings do too.
fn strip_digit_separators(text: &str) -> Option<String> {
    let mut stripped = String::with_capacity(text.len());
    let mut previous_is_digit = false;
    for (index, character) in text.char_indices() {
        if character == '_' {
            let next = text[index + 1..].chars().next();
            if !previous_is_digit || !next.is_some_and(|next| next.is_ascii_digit()) {
                return None;
            }
            continue;
        }
        previous_is_digit = character.is_ascii_digit();
        stripped.push(character);
    }
    Some(stripped)
}

pub(super) fn bool_scalar(value: &JsonValue) -> Option<bool> {
    match value {
        JsonValue::Bool(flag) => Some(*flag),
        JsonValue::Number(number) => {
            let Ok(amount) = parse_decimal_lexeme(&number.to_string()) else {
                return None;
            };
            if amount == Decimal::ONE {
                Some(true)
            } else if amount == Decimal::ZERO {
                Some(false)
            } else {
                None
            }
        }
        JsonValue::String(text) => pydantic_bool_text(text),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => None,
    }
}

// Pydantic calls an integer in i64 range or an integral float unparsable, and every other number a type error.
pub(super) fn bool_number_is_parsing(value: &JsonValue) -> bool {
    let JsonValue::Number(number) = value else {
        return false;
    };
    let lexeme = number.to_string();
    if lexeme.contains(['.', 'e', 'E']) {
        return parse_decimal_lexeme(&lexeme).is_ok_and(|amount| amount.fract().is_zero());
    }
    number.as_i64().is_some()
}

// Pydantic's bool field accepts these twelve spellings, case-insensitively and without trimming.
fn pydantic_bool_text(text: &str) -> Option<bool> {
    let lowered = text.to_ascii_lowercase();
    if lowered == "1"
        || lowered == "true"
        || lowered == "t"
        || lowered == "yes"
        || lowered == "y"
        || lowered == "on"
    {
        return Some(true);
    }
    if lowered == "0"
        || lowered == "false"
        || lowered == "f"
        || lowered == "no"
        || lowered == "n"
        || lowered == "off"
    {
        return Some(false);
    }
    None
}

// Python's float() accepts a leading plus, a missing integer part, a trailing dot and inf/nan names, and Pydantic coerces strings with it.
fn normalized_number(text: &str) -> String {
    let mut normalized = text.strip_prefix('+').unwrap_or(text).to_owned();
    if normalized.starts_with('.') {
        normalized.insert(0, '0');
    }
    if normalized.ends_with('.') {
        normalized.push('0');
    }
    normalized
}

fn float_lexeme_shaped(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let lowered = unsigned.to_ascii_lowercase();
    if matches!(lowered.as_str(), "inf" | "infinity" | "nan") {
        return true;
    }
    let mantissa = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => {
            if !exponent_digits(exponent) {
                return false;
            }
            mantissa
        }
        None => unsigned,
    };
    decimal_digits(mantissa)
}

fn decimal_digits(text: &str) -> bool {
    let mut digits = false;
    let mut dot = false;
    for character in text.chars() {
        match character {
            '0'..='9' => digits = true,
            '.' if !dot => dot = true,
            _ => return false,
        }
    }
    digits
}

fn exponent_digits(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let digits = unsigned.chars().all(|character| character.is_ascii_digit());
    !unsigned.is_empty() && digits
}

fn unrepresentable(label: &str, provider: &str) -> DecodeError {
    DecodeError::Unrepresentable {
        message: format!("{label} for {provider} must be a finite, representable number"),
    }
}
