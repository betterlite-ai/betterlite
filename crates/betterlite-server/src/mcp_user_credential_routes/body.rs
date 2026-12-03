use std::str;

use axum::Json;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use betterlite_models::decisions::Json as JsonValue;
use indexmap::IndexMap;
use serde::Serialize;
use thiserror::Error;

const REQUIRED: &str = "Field required";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const ATTRIBUTES_TYPE: &str = "Input should be a valid dictionary or object to extract fields from";
const STRING_TYPE: &str = "Input should be a valid string";
const BOOL_TYPE: &str = "Input should be a valid boolean";
const INT_TYPE: &str = "Input should be a valid integer";
const LIST_TYPE: &str = "Input should be a valid list";
const UNREADABLE_BODY: &str = "There was an error parsing the body";

pub mod oauth;
pub mod user_credential;

// FastAPI's items carry type, loc and msg; its input and ctx would echo a submitted secret (deviations)
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: &'static str,
}

#[derive(Debug, Error)]
pub enum InputRefusal {
    #[error("the request does not match the declared types")]
    Validation(Vec<Issue>),
    #[error("the request body could not be read")]
    Unreadable,
}

#[derive(Serialize)]
struct IssuesBody {
    detail: Vec<Issue>,
}

#[derive(Serialize)]
struct TextBody {
    detail: &'static str,
}

impl InputRefusal {
    pub(crate) const fn class_name(&self) -> &'static str {
        match self {
            Self::Validation(_) => "RequestValidationError",
            Self::Unreadable => "HTTPException",
        }
    }

    pub(crate) const fn status(&self) -> StatusCode {
        match self {
            Self::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Unreadable => StatusCode::BAD_REQUEST,
        }
    }
}

impl IntoResponse for InputRefusal {
    fn into_response(self) -> Response {
        match self {
            Self::Validation(issues) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(IssuesBody { detail: issues }),
            )
                .into_response(),
            Self::Unreadable => (
                StatusCode::BAD_REQUEST,
                Json(TextBody {
                    detail: UNREADABLE_BODY,
                }),
            )
                .into_response(),
        }
    }
}

fn object_body(
    content_type: Option<&HeaderValue>,
    body: &[u8],
) -> Result<IndexMap<String, JsonValue>, InputRefusal> {
    if body.is_empty() {
        return Err(missing_body());
    }
    if !reads_as_json(content_type) {
        return Err(not_a_dictionary());
    }
    object_value(parse_body(body)?)
}

fn parse_body(body: &[u8]) -> Result<JsonValue, InputRefusal> {
    let Ok(text) = str::from_utf8(body) else {
        return Err(InputRefusal::Unreadable);
    };
    let Ok(parsed) = serde_json::from_str::<JsonValue>(text) else {
        return Err(InputRefusal::Validation(vec![issue(
            "json_invalid",
            &["body"],
            JSON_DECODE_ERROR,
        )]));
    };
    Ok(parsed)
}

fn object_value(parsed: JsonValue) -> Result<IndexMap<String, JsonValue>, InputRefusal> {
    match parsed {
        JsonValue::Object(fields) => Ok(fields),
        JsonValue::Null => Err(missing_body()),
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) | JsonValue::List(_) => {
            Err(not_a_dictionary())
        }
    }
}

fn missing_body() -> InputRefusal {
    InputRefusal::Validation(vec![issue("missing", &["body"], REQUIRED)])
}

fn not_a_dictionary() -> InputRefusal {
    InputRefusal::Validation(vec![issue(
        "model_attributes_type",
        &["body"],
        ATTRIBUTES_TYPE,
    )])
}

// One field of the declared pydantic shape: what LiteLLM would accept, and the message it reports
#[derive(Clone, Copy)]
enum Want {
    RequiredText,
    OptionalText,
    Bool,
    Integer,
    Texts,
}

impl Want {
    const fn error(self) -> (&'static str, &'static str) {
        match self {
            Self::RequiredText | Self::OptionalText => ("string_type", STRING_TYPE),
            Self::Bool => ("bool_type", BOOL_TYPE),
            Self::Integer => ("int_type", INT_TYPE),
            Self::Texts => ("list_type", LIST_TYPE),
        }
    }
}

fn take<T>(
    fields: &mut IndexMap<String, JsonValue>,
    name: &str,
    want: Want,
    issues: &mut Vec<Issue>,
    convert: fn(JsonValue) -> Option<T>,
) -> Option<T> {
    let Some(value) = fields.shift_remove(name) else {
        if matches!(want, Want::RequiredText) {
            issues.push(issue("missing", &["body", name], REQUIRED));
        }
        return None;
    };
    // an optional field reads an explicit null as its default, except a bool, which is never null
    if !matches!(want, Want::RequiredText | Want::Bool)
        && let JsonValue::Null = value
    {
        return None;
    }
    match convert(value) {
        Some(value) => Some(value),
        None => {
            let (kind, message) = want.error();
            issues.push(issue(kind, &["body", name], message));
            None
        }
    }
}

fn text_value(value: JsonValue) -> Option<String> {
    if let JsonValue::Text(text) = value {
        return Some(text);
    }
    None
}

fn bool_value(value: JsonValue) -> Option<bool> {
    if let JsonValue::Bool(flag) = value {
        return Some(flag);
    }
    None
}

fn int_value(value: JsonValue) -> Option<i64> {
    if let JsonValue::Number(number) = value {
        return number.as_i64();
    }
    None
}

fn list_items(value: JsonValue) -> Option<Vec<JsonValue>> {
    if let JsonValue::List(items) = value {
        return Some(items);
    }
    None
}

fn texts_at(items: Vec<JsonValue>, name: &str, issues: &mut Vec<Issue>) -> Vec<String> {
    let mut texts = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        match item {
            JsonValue::Text(text) => texts.push(text),
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::List(_)
            | JsonValue::Object(_) => {
                let position = index.to_string();
                issues.push(issue(
                    "string_type",
                    &["body", name, position.as_str()],
                    STRING_TYPE,
                ));
            }
        }
    }
    texts
}

fn checked<T>(value: Option<T>, issues: Vec<Issue>) -> Result<T, InputRefusal> {
    if !issues.is_empty() {
        return Err(InputRefusal::Validation(issues));
    }
    match value {
        Some(value) => Ok(value),
        None => Err(InputRefusal::Validation(Vec::new())),
    }
}

// FastAPI's test: an absent or empty header parses JSON, and so does an application/*+json subtype
fn reads_as_json(content_type: Option<&HeaderValue>) -> bool {
    let Some(header) = content_type else {
        return true;
    };
    let Ok(raw) = header.to_str() else {
        return false;
    };
    if raw.is_empty() {
        return true;
    }
    let essence = raw.split(';').next().unwrap_or_default().trim();
    let Some((main, subtype)) = essence.split_once('/') else {
        return false;
    };
    if !main.eq_ignore_ascii_case("application") {
        return false;
    }
    subtype.eq_ignore_ascii_case("json") || subtype.to_ascii_lowercase().ends_with("+json")
}

fn issue(kind: &'static str, loc: &[&str], msg: &'static str) -> Issue {
    let mut parts = Vec::with_capacity(loc.len());
    for part in loc {
        parts.push(String::from(*part));
    }
    Issue {
        kind,
        loc: parts,
        msg,
    }
}
