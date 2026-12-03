use std::str;

use axum::Json;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::error::Category;
use serde_path_to_error::Segment;
use thiserror::Error;

const REQUIRED: &str = "Field required";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const ATTRIBUTES_TYPE: &str = "Input should be a valid dictionary or object to extract fields from";
const STRING_TYPE: &str = "Input should be a valid string";
const BOOL_TYPE: &str = "Input should be a valid boolean";
const INT_TYPE: &str = "Input should be a valid integer";
const LIST_TYPE: &str = "Input should be a valid list";
const UNREADABLE_BODY: &str = "There was an error parsing the body";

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
    // The exception class and status FastAPI reports for this failure
    pub(crate) const fn report(&self) -> (&'static str, StatusCode) {
        match self {
            Self::Validation(_) => ("RequestValidationError", StatusCode::UNPROCESSABLE_ENTITY),
            Self::Unreadable => ("HTTPException", StatusCode::BAD_REQUEST),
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

// FastAPI reads the body into the declared shape, so each value goes straight into its field's type
pub fn decode_object<T>(content_type: Option<&HeaderValue>, body: &[u8]) -> Result<T, InputRefusal>
where
    T: DeserializeOwned,
{
    if body.is_empty() {
        return Err(InputRefusal::Validation(vec![issue(
            "missing",
            &["body"],
            REQUIRED,
        )]));
    }
    if !reads_as_json(content_type) {
        return Err(not_a_dictionary());
    }
    let Ok(text) = str::from_utf8(body) else {
        return Err(InputRefusal::Unreadable);
    };
    // serde also reads a struct from a positional array, and FastAPI's model is an object only
    if text.trim_start().starts_with('[') {
        return Err(if serde_json::from_str::<IgnoredAny>(text).is_ok() {
            not_a_dictionary()
        } else {
            InputRefusal::Validation(vec![issue("json_invalid", &["body"], JSON_DECODE_ERROR)])
        });
    }
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let decoded = serde_path_to_error::deserialize(&mut deserializer)
        .map_err(|source| typed_refusal(&source))?;
    deserializer.end().map_err(|_error| {
        InputRefusal::Validation(vec![issue("json_invalid", &["body"], JSON_DECODE_ERROR)])
    })?;
    Ok(decoded)
}

// serde reports the failing field path and reason; this renders the issue FastAPI would raise
fn typed_refusal(source: &serde_path_to_error::Error<serde_json::Error>) -> InputRefusal {
    if matches!(source.inner().classify(), Category::Syntax | Category::Eof) {
        return InputRefusal::Validation(vec![issue("json_invalid", &["body"], JSON_DECODE_ERROR)]);
    }
    let message = source.inner().to_string();
    if let Some(field) = message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split_once('`'))
        .map(|(field, _end)| field)
    {
        return InputRefusal::Validation(vec![issue("missing", &["body", field], REQUIRED)]);
    }
    let (loc, kind, msg) = field_path(source);
    if loc.len() == 1 {
        // pydantic reads a null body as a missing one, and any other scalar or list as no object
        if message.starts_with("invalid type: null") {
            return InputRefusal::Validation(vec![issue("missing", &["body"], REQUIRED)]);
        }
        return not_a_dictionary();
    }
    InputRefusal::Validation(vec![Issue { kind, loc, msg }])
}

// each segment of serde's path names the failing field, and the issue kind follows the field's type
fn field_path(
    source: &serde_path_to_error::Error<serde_json::Error>,
) -> (Vec<String>, &'static str, &'static str) {
    let mut loc = vec![String::from("body")];
    let mut kind = "model_attributes_type";
    let mut msg = ATTRIBUTES_TYPE;
    for segment in source.path() {
        match segment {
            Segment::Map { key } => {
                loc.push(String::from(key.as_str()));
                let (field_kind, field_msg) = match key.as_str() {
                    "credential" | "access_token" | "refresh_token" => ("string_type", STRING_TYPE),
                    "save" => ("bool_type", BOOL_TYPE),
                    "expires_in" => ("int_type", INT_TYPE),
                    "scopes" => ("list_type", LIST_TYPE),
                    _ => (kind, msg),
                };
                kind = field_kind;
                msg = field_msg;
            }
            Segment::Seq { index } => {
                loc.push(index.to_string());
                kind = "string_type";
                msg = STRING_TYPE;
            }
            Segment::Enum { variant } => loc.push(String::from(variant.as_str())),
            Segment::Unknown => {}
        }
    }
    (loc, kind, msg)
}

fn not_a_dictionary() -> InputRefusal {
    InputRefusal::Validation(vec![issue(
        "model_attributes_type",
        &["body"],
        ATTRIBUTES_TYPE,
    )])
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
    main.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json") || subtype.to_ascii_lowercase().ends_with("+json"))
}

fn issue(kind: &'static str, loc: &[&str], msg: &'static str) -> Issue {
    let parts = loc.iter().map(|part| String::from(*part)).collect();
    Issue {
        kind,
        loc: parts,
        msg,
    }
}
