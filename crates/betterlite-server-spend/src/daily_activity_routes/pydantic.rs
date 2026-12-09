use std::collections::BTreeMap;

use betterlite_server_management::user_activity::query::QueryIssue;

const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";
const BOOL_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";

pub(super) fn integer(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> Option<i64> {
    let text = values.get(name)?;
    let parsed = pydantic_int(text);
    if parsed.is_none() {
        issues.push(issue("int_parsing", name, INT_MESSAGE));
    }
    parsed
}

pub(super) fn flag(
    values: &BTreeMap<String, String>,
    name: &'static str,
    default: bool,
    issues: &mut Vec<QueryIssue>,
) -> bool {
    let Some(text) = values.get(name) else {
        return default;
    };
    let parsed = pydantic_bool(text);
    if parsed.is_none() {
        issues.push(issue("bool_parsing", name, BOOL_MESSAGE));
    }
    parsed.unwrap_or(default)
}

pub(super) fn issue(kind: &'static str, name: &'static str, message: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: message.to_owned(),
    }
}

// pydantic reads an int from text: surrounding whitespace, one sign, digit groups joined by single underscores, and a fraction of zeros only
fn pydantic_int(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let negative = trimmed.starts_with('-');
    let (integral, fraction) = unsigned
        .split_once('.')
        .map_or((unsigned, None), |(integral, fraction)| {
            (integral, Some(fraction))
        });
    if fraction.is_some_and(|digits| digits.is_empty() || !digits.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    let mut magnitude = 0_u128;
    for group in integral.split('_') {
        if group.is_empty() || !group.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        for byte in group.bytes() {
            let digit = byte.checked_sub(b'0')?;
            magnitude = magnitude
                .saturating_mul(10_u128)
                .saturating_add(u128::from(digit));
        }
    }
    Some(if negative {
        i64::try_from(magnitude).map_or(i64::MIN, i64::saturating_neg)
    } else {
        i64::try_from(magnitude).unwrap_or(i64::MAX)
    })
}

fn pydantic_bool(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        // ast-grep-ignore: no-python-habits - pydantic's bool_parsing accepts these literals; betterlite-env's flag omits t, f, y, n and reads an empty value as unset
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        // ast-grep-ignore: no-python-habits - the true half of the same bool_parsing list
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        _ => None,
    }
}
