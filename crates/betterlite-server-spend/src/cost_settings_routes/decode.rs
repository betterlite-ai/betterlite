use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rust_decimal::Decimal;
use serde::Serialize;

mod margin;
mod scalar;

use self::margin::margin_amount;
use self::scalar::bool_number_is_parsing;
use self::scalar::bool_scalar;
use self::scalar::scalar_decimal;

const BODY: &str = "body";
const ENABLED: &str = "enabled";
const FLOAT: &str = "float";
const DICT_FLOAT: &str = "dict[str,float]";
const BOOL_PARSING_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";
const BOOL_TYPE_MESSAGE: &str = "Input should be a valid boolean";
const DICT_TYPE_MESSAGE: &str = "Input should be a valid dictionary";
const FIELD_REQUIRED_MESSAGE: &str = "Field required";
const JSON_DECODE_MESSAGE: &str = "JSON decode error";
const MODEL_TYPE_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
const NUMBER_TYPE_MESSAGE: &str = "Input should be a valid number";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostManagementKind {
    Discount,
    Margin,
    BlockUnpriced,
}

#[derive(Debug, PartialEq)]
pub enum CostManagementBody {
    Discount(BTreeMap<String, Decimal>),
    Margin(BTreeMap<String, MarginAmount>),
    BlockUnpriced { enabled: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarginAmount {
    Percentage(Decimal),
    Fields(BTreeMap<String, Decimal>),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("the request body does not match the endpoint's model")]
    Validation(Vec<ValidationIssue>),
    #[error("{message}")]
    Unrepresentable { message: String },
}

// FastAPI's public validation envelope: the error type, the location and the message, with the input dropped.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ValidationIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: Vec<LocPart>,
    pub msg: &'static str,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum LocPart {
    Field(String),
    Index(usize),
}

pub fn decode_request_body(
    bytes: &[u8],
    content_type: Option<&str>,
    kind: CostManagementKind,
) -> Result<CostManagementBody, DecodeError> {
    if bytes.is_empty() || content_type.is_some_and(is_json_content_type) {
        return decode_cost_management_body(bytes, kind);
    }
    Err(non_object_body(kind))
}

// FastAPI reads a body as JSON only when its content type names JSON, and hands Pydantic the raw bytes otherwise.
fn is_json_content_type(value: &str) -> bool {
    let essence = value.split(';').next().unwrap_or_default().trim();
    let Some((main, subtype)) = essence.split_once('/') else {
        return false;
    };
    main.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json") || subtype.to_ascii_lowercase().ends_with("+json"))
}

fn non_object_body(kind: CostManagementKind) -> DecodeError {
    match kind {
        CostManagementKind::Discount | CostManagementKind::Margin => dict_type(),
        CostManagementKind::BlockUnpriced => model_attributes_type(),
    }
}

pub fn decode_cost_management_body(
    bytes: &[u8],
    kind: CostManagementKind,
) -> Result<CostManagementBody, DecodeError> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(json_invalid(0));
    };
    if text.is_empty() {
        return Err(missing_body());
    }
    let value = match serde_json::from_str::<JsonValue>(text) {
        Ok(value) => value,
        Err(error) => return Err(json_invalid(json_position(text, &error))),
    };
    match kind {
        CostManagementKind::Discount => decode_entries(value).map(CostManagementBody::Discount),
        CostManagementKind::Margin => decode_entries(value).map(CostManagementBody::Margin),
        CostManagementKind::BlockUnpriced => {
            decode_block(value).map(|enabled| CostManagementBody::BlockUnpriced { enabled })
        }
    }
}

trait EntryAmount: Sized {
    fn decode_entry(provider: &str, entry: &JsonValue) -> Result<Self, DecodeError>;
}

impl EntryAmount for Decimal {
    fn decode_entry(provider: &str, entry: &JsonValue) -> Result<Self, DecodeError> {
        scalar_decimal("Discount", provider, field_loc(&[BODY, provider]), entry)
    }
}

impl EntryAmount for MarginAmount {
    fn decode_entry(provider: &str, entry: &JsonValue) -> Result<Self, DecodeError> {
        margin_amount(provider, entry)
    }
}

fn decode_entries<T>(value: JsonValue) -> Result<BTreeMap<String, T>, DecodeError>
where
    T: EntryAmount,
{
    let JsonValue::Object(entries) = value else {
        return Err(dict_type());
    };
    let mut amounts = BTreeMap::new();
    let mut issues = Vec::new();
    for (provider, entry) in entries {
        match T::decode_entry(&provider, &entry) {
            Ok(amount) => {
                amounts.insert(provider, amount);
            }
            Err(DecodeError::Validation(mut found)) => issues.append(&mut found),
            Err(error) => return Err(error),
        }
    }
    if issues.is_empty() {
        Ok(amounts)
    } else {
        Err(DecodeError::Validation(issues))
    }
}

fn decode_block(value: JsonValue) -> Result<bool, DecodeError> {
    let JsonValue::Object(mut fields) = value else {
        return Err(model_attributes_type());
    };
    let Some(enabled) = fields.remove(ENABLED) else {
        return Err(DecodeError::Validation(vec![ValidationIssue {
            kind: "missing",
            loc: field_loc(&[BODY, ENABLED]),
            msg: FIELD_REQUIRED_MESSAGE,
        }]));
    };
    let loc = field_loc(&[BODY, ENABLED]);
    match &enabled {
        JsonValue::Bool(flag) => Ok(*flag),
        JsonValue::Number(_) => match bool_scalar(&enabled) {
            Some(flag) => Ok(flag),
            None if bool_number_is_parsing(&enabled) => Err(bool_parsing_issue(loc)),
            None => Err(bool_type_issue(loc)),
        },
        JsonValue::String(_) => match bool_scalar(&enabled) {
            Some(flag) => Ok(flag),
            None => Err(bool_parsing_issue(loc)),
        },
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => Err(bool_type_issue(loc)),
    }
}

fn bool_parsing_issue(loc: Vec<LocPart>) -> DecodeError {
    DecodeError::Validation(vec![ValidationIssue {
        kind: "bool_parsing",
        loc,
        msg: BOOL_PARSING_MESSAGE,
    }])
}

fn bool_type_issue(loc: Vec<LocPart>) -> DecodeError {
    DecodeError::Validation(vec![ValidationIssue {
        kind: "bool_type",
        loc,
        msg: BOOL_TYPE_MESSAGE,
    }])
}

fn json_position(text: &str, error: &serde_json::Error) -> usize {
    let mut position = error.column().saturating_sub(1);
    if error.line() != 1 {
        for line in text.split('\n').take(error.line().saturating_sub(1)) {
            position = position.saturating_add(line.len()).saturating_add(1);
        }
    }
    position
}

fn json_invalid(position: usize) -> DecodeError {
    DecodeError::Validation(vec![ValidationIssue {
        kind: "json_invalid",
        loc: vec![LocPart::Field(BODY.to_owned()), LocPart::Index(position)],
        msg: JSON_DECODE_MESSAGE,
    }])
}

fn missing_body() -> DecodeError {
    DecodeError::Validation(vec![ValidationIssue {
        kind: "missing",
        loc: field_loc(&[BODY]),
        msg: FIELD_REQUIRED_MESSAGE,
    }])
}

fn dict_type() -> DecodeError {
    DecodeError::Validation(vec![ValidationIssue {
        kind: "dict_type",
        loc: field_loc(&[BODY]),
        msg: DICT_TYPE_MESSAGE,
    }])
}

fn model_attributes_type() -> DecodeError {
    DecodeError::Validation(vec![ValidationIssue {
        kind: "model_attributes_type",
        loc: field_loc(&[BODY]),
        msg: MODEL_TYPE_MESSAGE,
    }])
}

fn field_loc(parts: &[&str]) -> Vec<LocPart> {
    let mut loc = Vec::with_capacity(parts.len());
    for part in parts {
        loc.push(LocPart::Field((*part).to_owned()));
    }
    loc
}
