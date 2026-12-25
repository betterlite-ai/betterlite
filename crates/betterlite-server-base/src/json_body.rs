use std::str::from_utf8;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::DetailBody;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::error::Category;
use serde_path_to_error::Segment;
use thiserror::Error;

const BODY: &str = "body";
const FIELD_REQUIRED: &str = "Field required";
const JSON_DECODE_ERROR: &str = "JSON decode error";

// FastAPI's request validation error: one issue with the path into the body that failed
#[derive(Debug, Error, Serialize)]
#[error("{msg}")]
pub struct BodyError {
    #[serde(rename = "type")]
    issue_type: &'static str,
    loc: Vec<Location>,
    msg: String,
    // where JSON syntax failed, in characters as Python counts them, for routes that report it
    #[serde(skip)]
    offset: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Location {
    Field(String),
    Position(usize),
}

// FastAPI reads an empty or null body as a missing one, and any other bytes as JSON
pub fn decode_body<Body>(bytes: &[u8]) -> Result<Body, BodyError>
where
    Body: DeserializeOwned,
{
    if bytes.is_empty() || bytes.trim_ascii() == b"null" {
        return Err(BodyError {
            issue_type: "missing",
            loc: vec![Location::Field(BODY.to_owned())],
            msg: FIELD_REQUIRED.to_owned(),
            offset: None,
        });
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let decoded = serde_path_to_error::deserialize(&mut deserializer)
        .map_err(|error| issue(bytes, &error))?;
    deserializer
        .end()
        .map_err(|trailing| invalid_json(bytes, &trailing))?;
    Ok(decoded)
}

fn invalid_json(bytes: &[u8], error: &serde_json::Error) -> BodyError {
    BodyError {
        issue_type: "json_invalid",
        loc: vec![Location::Field(BODY.to_owned())],
        msg: JSON_DECODE_ERROR.to_owned(),
        offset: Some(json_error_position(bytes, error)),
    }
}

// Python's JSONDecodeError.pos: an EOF points at the end of the input, an offending byte at itself.
#[must_use]
pub fn json_error_position(bytes: &[u8], error: &serde_json::Error) -> usize {
    let offset = match error.classify() {
        Category::Eof => error.column(),
        Category::Syntax | Category::Data | Category::Io => error.column().saturating_sub(1),
    };
    let Ok(text) = from_utf8(bytes) else {
        return offset;
    };
    let line_start = bytes
        .split(|byte| *byte == b'\n')
        .take(error.line().saturating_sub(1))
        .map(|line| line.len().saturating_add(1))
        .sum::<usize>();
    let target = line_start.saturating_add(offset).min(bytes.len());
    text.get(..target)
        .map_or(offset, |prefix| prefix.chars().count())
}

fn issue(bytes: &[u8], error: &serde_path_to_error::Error<serde_json::Error>) -> BodyError {
    if matches!(error.inner().classify(), Category::Syntax | Category::Eof) {
        return invalid_json(bytes, error.inner());
    }
    let mut loc = vec![Location::Field(BODY.to_owned())];
    for segment in error.path() {
        match segment {
            Segment::Seq { index } => loc.push(Location::Position(*index)),
            Segment::Map { key } => loc.push(Location::Field(key.clone())),
            Segment::Enum { variant } => loc.push(Location::Field(variant.clone())),
            Segment::Unknown => {}
        }
    }
    let message = error.inner().to_string();
    let missing = message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.split_once('`'));
    if let Some((field, _position)) = missing {
        loc.push(Location::Field(field.to_owned()));
        return BodyError {
            issue_type: "missing",
            loc,
            msg: FIELD_REQUIRED.to_owned(),
            offset: None,
        };
    }
    BodyError {
        issue_type: "value_error",
        loc,
        msg: message,
        offset: None,
    }
}

impl BodyError {
    // a route-level issue for a field the declared model accepted but the route refuses
    #[must_use]
    pub fn value_error(path: &[&str], message: String) -> Self {
        Self {
            issue_type: "value_error",
            loc: path
                .iter()
                .map(|part| Location::Field(String::from(*part)))
                .collect(),
            msg: message,
            offset: None,
        }
    }

    // pydantic's syntax offset and type names; `booleans` names lax boolean fields with custom errors
    #[must_use]
    pub fn typed(mut self, booleans: &[&str]) -> Self {
        if let Some(offset) = self.offset.take() {
            self.loc.push(Location::Position(offset));
            return self;
        }
        let boolean = matches!(
            self.loc.last(),
            Some(Location::Field(name)) if booleans.contains(&name.as_str())
        );
        // serde_path_to_error already ends loc with the rejected key, as pydantic's [body, <field>] does
        let expected = if self.msg.starts_with("unknown field `") {
            Some(("extra_forbidden", "Extra inputs are not permitted"))
        } else if boolean {
            Some((
                "bool_parsing",
                "Input should be a valid boolean, unable to interpret input",
            ))
        } else if self.msg.contains("expected a sequence") {
            Some(("list_type", "Input should be a valid list"))
        } else if self.msg.contains("expected a string") {
            Some(("string_type", "Input should be a valid string"))
        } else {
            None
        };
        if let Some((issue_type, message)) = expected {
            self.issue_type = issue_type;
            message.clone_into(&mut self.msg);
        }
        self
    }
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        let body = DetailBody { detail: [self] };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}
