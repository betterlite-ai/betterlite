use crate::settings_services::schema::SchemaNode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::scim_records::lax_bool::ScimBool;
use betterlite_server_management::ui_settings_routes::decode::{LocationPart, ValidationIssue};
use rust_decimal::{Decimal, prelude::ToPrimitive as _};

pub(super) fn normalize(
    name: &'static str,
    value: &mut JsonValue,
    node: &SchemaNode,
    issues: &mut Vec<ValidationIssue>,
) {
    let error = match node.schema_type.as_deref() {
        Some("boolean") => boolean(value),
        Some("integer" | "number") => numeric(value, node),
        Some("string") if !value.is_string() => {
            Some(("string_type", "Input should be a valid string"))
        }
        Some("array") => return strings(name, value, issues),
        Some(_) | None => None,
    };
    if let Some((kind, msg)) = error {
        issues.push(ValidationIssue {
            kind,
            loc: vec![LocationPart::Field("body"), LocationPart::Field(name)],
            msg,
        });
    }
}

type Issue = (&'static str, &'static str);
const INT_PARSING: Issue = (
    "int_parsing",
    "Input should be a valid integer, unable to parse string as an integer",
);
const FLOAT_PARSING: Issue = (
    "float_parsing",
    "Input should be a valid number, unable to parse string as a number",
);
fn boolean(value: &mut JsonValue) -> Option<Issue> {
    if let JsonValue::Number(number) = value
        && let Some(integer) = number.as_f64().and_then(|float| {
            if float.fract() == 0.0_f64 {
                float.to_i64()
            } else {
                None
            }
        })
    {
        *value = JsonValue::from(integer);
    }
    match serde_json::from_value::<ScimBool>(value.clone()) {
        Ok(flag) => {
            *value = JsonValue::Bool(flag.0);
            None
        }
        Err(_) if value.is_string() || value.as_i64().is_some() => Some((
            "bool_parsing",
            "Input should be a valid boolean, unable to interpret input",
        )),
        Err(_) => Some(("bool_type", "Input should be a valid boolean")),
    }
}

fn numeric(value: &mut JsonValue, node: &SchemaNode) -> Option<Issue> {
    let integer = node.schema_type.as_deref() == Some("integer");
    let number = match number(value, integer) {
        Ok(number) => number,
        Err(issue) => return Some(issue),
    };
    if let Some(issue) = bounds(number, node) {
        return Some(issue);
    }
    if integer {
        let Some(whole) = whole(value, number) else {
            return Some((
                "int_parsing_size",
                "Unable to parse input string as an integer, exceeded maximum size",
            ));
        };
        *value = JsonValue::from(whole);
    } else {
        *value = JsonValue::from(number);
    }
    None
}

fn whole(value: &JsonValue, number: f64) -> Option<i64> {
    match value {
        JsonValue::Number(raw) => raw.as_i64().or_else(|| number.to_i64()),
        JsonValue::String(text) => numeric_text(text)?.parse::<Decimal>().ok()?.to_i64(),
        JsonValue::Bool(_) => number.to_i64(),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => None,
    }
}

fn number(value: &JsonValue, integer: bool) -> Result<f64, Issue> {
    let parsing = if integer { INT_PARSING } else { FLOAT_PARSING };
    let number = match value {
        JsonValue::Number(number) => number.as_f64().ok_or(parsing)?,
        JsonValue::Bool(flag) => f64::from(u8::from(*flag)),
        JsonValue::String(text) => {
            if integer && !integer_text(text) {
                return Err(parsing);
            }
            numeric_text(text)
                .ok_or(parsing)?
                .parse::<f64>()
                .map_err(|_error| parsing)?
        }
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => {
            return Err(if integer {
                ("int_type", "Input should be a valid integer")
            } else {
                ("float_type", "Input should be a valid number")
            });
        }
    };
    if integer && (!number.is_finite() || number.fract() != 0.0_f64) {
        return Err(if value.is_string() {
            parsing
        } else {
            (
                "int_from_float",
                "Input should be a valid integer, got a number with a fractional part",
            )
        });
    }
    Ok(number)
}

fn integer_text(text: &str) -> bool {
    if text.contains(['e', 'E']) {
        return false;
    }
    if let Some((whole, fraction)) = text.trim().split_once('.') {
        !whole.trim_start_matches(['+', '-']).is_empty()
            && !fraction.is_empty()
            && fraction.bytes().all(|byte| byte == b'0')
    } else {
        true
    }
}

fn numeric_text(text: &str) -> Option<String> {
    let mut result = String::new();
    let mut previous_digit = false;
    let mut chars = text.trim().chars().peekable();
    while let Some(character) = chars.next() {
        if character == '_' {
            if !previous_digit || !chars.peek().is_some_and(char::is_ascii_digit) {
                return None;
            }
            previous_digit = false;
        } else {
            result.push(character);
            previous_digit = character.is_ascii_digit();
        }
    }
    Some(result)
}

fn bounds(number: f64, node: &SchemaNode) -> Option<Issue> {
    for key in ["maximum", "minimum"] {
        let Some(limit) = node.passthrough.get(key).and_then(JsonValue::as_f64) else {
            continue;
        };
        if key == "maximum" && (number.is_nan() || number > limit) {
            return Some(("less_than_equal", "Input exceeds the maximum"));
        }
        if key == "minimum" && (number.is_nan() || number < limit) {
            return Some(("greater_than_equal", "Input is below the minimum"));
        }
    }
    None
}

fn strings(name: &'static str, value: &JsonValue, issues: &mut Vec<ValidationIssue>) {
    let loc = vec![LocationPart::Field("body"), LocationPart::Field(name)];
    match value {
        JsonValue::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                if !item.is_string() {
                    let mut position = loc.clone();
                    position.push(LocationPart::Index(index));
                    issues.push(ValidationIssue {
                        kind: "string_type",
                        loc: position,
                        msg: "Input should be a valid string",
                    });
                }
            }
        }
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Object(_) => issues.push(ValidationIssue {
            kind: "list_type",
            loc,
            msg: "Input should be a valid list",
        }),
    }
}
