use betterlite_prompts::arguments::json::Json;
use betterlite_server_management::user_activity::query::{boolean, parse_int_text};
use num_traits::ToPrimitive as _;
use serde_json::Number;

use super::IssueKind;

pub(super) fn flag(value: &mut Json) -> Result<(), IssueKind> {
    let flag = match value {
        Json::Bool(_) => return Ok(()),
        Json::Text(text) => boolean(text).ok_or(IssueKind::BoolParsing)?,
        Json::Number(number) => {
            let integer = if number.is_f64() {
                whole_float(number).map_err(|_error| IssueKind::BoolType)?
            } else {
                number.as_i64().ok_or(IssueKind::BoolType)?
            };
            match integer {
                0 => false,
                1 => true,
                _ => return Err(IssueKind::BoolParsing),
            }
        }
        Json::Null | Json::List(_) | Json::Object(_) => return Err(IssueKind::BoolType),
    };
    *value = Json::Bool(flag);
    Ok(())
}

pub(super) fn integer(value: &mut Json) -> Result<(), IssueKind> {
    let integer = match value {
        Json::Bool(flag) => i64::from(*flag),
        Json::Number(number) if number.as_str().contains(['.', 'e', 'E']) => whole_float(number)?,
        // The request carries i64. The shared parser saturates larger integers outside the SQL INTEGER range.
        Json::Number(number) => parse_int_text(number.as_str()).ok_or(IssueKind::IntParsing)?,
        Json::Text(text) => integer_text(text)?,
        Json::Null | Json::List(_) | Json::Object(_) => return Err(IssueKind::IntType),
    };
    *value = Json::Number(Number::from(integer));
    Ok(())
}

fn whole_float(number: &Number) -> Result<i64, IssueKind> {
    let float = number.as_f64().ok_or(IssueKind::FiniteNumber)?;
    if float.fract() != 0.0_f64 {
        return Err(IssueKind::IntFromFloat);
    }
    // Pydantic requires a float strictly inside both signed bounds, even at exactly -2^63.
    float
        .to_i64()
        .filter(|whole| *whole != i64::MIN)
        .ok_or(IssueKind::IntParsingSize)
}

fn integer_text(value: &str) -> Result<i64, IssueKind> {
    const LIMIT: usize = 4_300;
    // Only the first, untrimmed JSON integer parse reports a size error. The retry reports parsing.
    if let Some(prefix) = value.get(..=LIMIT) {
        let digits = prefix.strip_prefix('-').unwrap_or(prefix);
        if !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(IssueKind::IntParsingSize);
        }
    }
    let trimmed = value.trim();
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if !unsigned.starts_with(|digit: char| digit.is_ascii_digit()) {
        return Err(IssueKind::IntParsing);
    }
    // On retry the parser skips zeros and separators together but retains a zero before a dot.
    let rest = unsigned.trim_start_matches(['0', '_']);
    let significant = if rest.is_empty() || rest.starts_with('.') {
        let start = unsigned.len().saturating_sub(rest.len()).saturating_sub(1);
        unsigned.get(start..).ok_or(IssueKind::IntParsing)?
    } else {
        rest
    };
    let sign = if trimmed.starts_with('-') { "-" } else { "" };
    let digits = clean_digits(significant)?;
    let cleaned = format!("{sign}{digits}");
    if cleaned.len() > LIMIT {
        return Err(IssueKind::IntParsing);
    }
    let number = cleaned
        .parse::<Number>()
        .map_err(|_error| IssueKind::IntParsing)?;
    parse_int_text(number.as_str()).ok_or(IssueKind::IntParsing)
}

fn clean_digits(text: &str) -> Result<String, IssueKind> {
    let digits = match text.split_once('.') {
        Some((whole, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0') =>
        {
            whole
        }
        Some(_) => return Err(IssueKind::IntParsing),
        None => text,
    };
    if digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'-' | b'_'))
    {
        return Err(IssueKind::IntParsing);
    }
    Ok(digits.replace('_', ""))
}

pub(super) fn timeout(value: &mut Json) -> Result<(), IssueKind> {
    let seconds = match value {
        Json::Bool(flag) => f64::from(u8::from(*flag)),
        Json::Number(number) if number.as_str().contains(['.', 'e', 'E']) => return Ok(()),
        Json::Number(number) => number.as_f64().ok_or(IssueKind::FloatType)?,
        Json::Text(text) => {
            let cleaned = if text.contains('_') {
                if text.starts_with('_') || text.ends_with('_') || text.contains("__") {
                    return Err(IssueKind::FloatParsing);
                }
                text.replace('_', "")
            } else {
                text.trim().to_owned()
            };
            cleaned
                .parse::<f64>()
                .map_err(|_error| IssueKind::FloatParsing)?
        }
        Json::Null | Json::List(_) | Json::Object(_) => return Err(IssueKind::FloatType),
    };
    // Non-finite timeouts pass field validation but cannot be forwarded as JSON numbers.
    if let Some(number) = Number::from_f64(seconds) {
        *value = Json::Number(number);
    }
    Ok(())
}
