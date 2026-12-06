use super::{
    ALIASES_DEFAULT_SIZE, IssueContext, KeyFlag, LIST_DEFAULT_PAGE, LIST_DEFAULT_SIZE,
    MAX_PAGE_SIZE, QueryIssue,
};

const INT_PARSING: &str = "Input should be a valid integer, unable to parse string as an integer";
const BOOL_PARSING: &str = "Input should be a valid boolean, unable to interpret input";

#[derive(Clone, Copy)]
pub(super) struct IntegerBounds {
    name: &'static str,
    default: i64,
    minimum: i64,
    maximum: i64,
}

pub(super) const PAGE_BOUNDS: IntegerBounds = IntegerBounds {
    name: "page",
    default: LIST_DEFAULT_PAGE,
    minimum: 1,
    maximum: i64::MAX,
};

pub(super) const LIST_SIZE_BOUNDS: IntegerBounds = IntegerBounds {
    name: "size",
    default: LIST_DEFAULT_SIZE,
    minimum: 1,
    maximum: MAX_PAGE_SIZE,
};

pub(super) const ALIASES_SIZE_BOUNDS: IntegerBounds = IntegerBounds {
    name: "size",
    default: ALIASES_DEFAULT_SIZE,
    minimum: 1,
    maximum: MAX_PAGE_SIZE,
};

pub(super) fn integer_param(
    raw: Option<&str>,
    bounds: IntegerBounds,
    issues: &mut Vec<QueryIssue>,
) -> i64 {
    let Some(text) = raw else {
        return bounds.default;
    };
    let Some(value) = python_int(text) else {
        issues.push(parsing_issue("int_parsing", bounds.name, INT_PARSING, text));
        return bounds.default;
    };
    if value < bounds.minimum {
        let ctx = IssueContext {
            ge: Some(bounds.minimum),
            le: None,
        };
        let msg = format!(
            "Input should be greater than or equal to {}",
            bounds.minimum
        );
        issues.push(bounded_issue(
            "greater_than_equal",
            bounds.name,
            &msg,
            text,
            ctx,
        ));
        return bounds.default;
    }
    if value > bounds.maximum {
        let ctx = IssueContext {
            ge: None,
            le: Some(bounds.maximum),
        };
        let msg = format!("Input should be less than or equal to {}", bounds.maximum);
        issues.push(bounded_issue(
            "less_than_equal",
            bounds.name,
            &msg,
            text,
            ctx,
        ));
        return bounds.default;
    }
    value
}

fn parsing_issue(
    kind: &'static str,
    name: &'static str,
    msg: &'static str,
    input: &str,
) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: String::from(msg),
        input: String::from(input),
        ctx: None,
    }
}

fn bounded_issue(
    kind: &'static str,
    name: &'static str,
    msg: &str,
    input: &str,
    ctx: IssueContext,
) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: String::from(msg),
        input: String::from(input),
        ctx: Some(ctx),
    }
}

pub(super) fn boolean_param(
    raw: Option<&str>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> KeyFlag {
    let Some(text) = raw else {
        return KeyFlag(false);
    };
    match bool_value(text) {
        Some(value) => KeyFlag(value),
        None => {
            issues.push(parsing_issue("bool_parsing", name, BOOL_PARSING, text));
            KeyFlag(false)
        }
    }
}

// pydantic's accepted spellings for a bool query value, case-insensitive
fn bool_value(text: &str) -> Option<bool> {
    let lowered = text.to_ascii_lowercase();
    match lowered.as_str() {
        "true" | "t" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "f" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

// Python's int(str) rules, then pydantic's integral decimal form such as "1.0", narrowed to i64
fn python_int(text: &str) -> Option<i64> {
    let trimmed = text.trim_matches(char::is_whitespace);
    let (negative, unsigned) = split_sign(trimmed);
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    let digits = underscored_digits(whole)?;
    if let Some(zeros) = fraction
        && (zeros.is_empty() || !zeros.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    let mut magnitude: i128 = 0;
    for character in digits.chars() {
        let digit = i128::from(character.to_digit(10)?);
        magnitude = magnitude.checked_mul(10)?.checked_add(digit)?;
    }
    let signed = match negative {
        true => magnitude.checked_neg()?,
        false => magnitude,
    };
    i64::try_from(signed).ok()
}

fn split_sign(text: &str) -> (bool, &str) {
    if let Some(rest) = text.strip_prefix('-') {
        return (true, rest);
    }
    (false, text.strip_prefix('+').unwrap_or(text))
}

// drops Python's digit separators and rejects everything that is not digits with single separators between
fn underscored_digits(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let mut digits = String::with_capacity(text.len());
    let mut previous_underscore = true;
    for character in text.chars() {
        if character == '_' {
            if previous_underscore {
                return None;
            }
            previous_underscore = true;
            continue;
        }
        if !character.is_ascii_digit() {
            return None;
        }
        digits.push(character);
        previous_underscore = false;
    }
    if previous_underscore {
        return None;
    }
    Some(digits)
}
