use betterlite_models::vantage_endpoints::VantageInitRequest;
use betterlite_models::vantage_endpoints::VantageSettingsUpdate;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::IgnoredAny;
use serde_json::{Deserializer, error::Category};
use serde_path_to_error::Segment;

const FIELD_REQUIRED: &str = "Field required";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const MODEL_ATTRIBUTES_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
const EXTRA_FORBIDDEN_MESSAGE: &str = "Extra inputs are not permitted";
const STRING_TYPE_MESSAGE: &str = "Input should be a valid string";
const EMPTY_CREDENTIAL_MESSAGE: &str = "Value error, must be a non-empty string";
const EMPTY_CREDENTIAL_SUFFIX: &str = " must be a non-empty string";

// The request body errors of the Vantage routes, shaped as FastAPI's validation issues.
#[derive(Debug, thiserror::Error)]
pub(super) enum VantageBodyError {
    #[error("the request body is empty")]
    Missing,
    #[error("the request body is not valid JSON")]
    InvalidJson,
    #[error("the request body is not a JSON object")]
    NotAnObject,
    #[error("the request body does not decode")]
    Body(Box<serde_path_to_error::Error<serde_json::Error>>),
}

#[derive(Debug, Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) loc: Vec<LocPart>,
    pub(super) msg: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(super) enum LocPart {
    Field(String),
    Index(usize),
}

pub(super) fn decode<T>(body: &[u8]) -> Result<T, VantageBodyError>
where
    T: DeserializeOwned,
{
    if body.is_empty() {
        return Err(VantageBodyError::Missing);
    }
    // A JSON document that does not open an object is pydantic's model_attributes_type, never a decoded model
    let object = body
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| byte == b'{');
    if !object {
        serde_json::from_slice::<IgnoredAny>(body)
            .map_err(|_error| VantageBodyError::InvalidJson)?;
        return Err(VantageBodyError::NotAnObject);
    }
    let mut deserializer = Deserializer::from_slice(body);
    let value = serde_path_to_error::deserialize(&mut deserializer)
        .map_err(|source| VantageBodyError::Body(Box::new(source)))?;
    deserializer
        .end()
        .map_err(|_error| VantageBodyError::InvalidJson)?;
    Ok(value)
}

// Both Vantage request bodies through the decoder and its issue mapping, for the fuzz target and its corpus replay
#[must_use]
pub fn decode_vantage_body(body: &[u8]) -> Vec<Issue> {
    let mut issues = Vec::new();
    if let Err(init_error) = decode::<VantageInitRequest>(body) {
        issues.push(init_error.issue());
    }
    if let Err(update_error) = decode::<VantageSettingsUpdate>(body) {
        issues.push(update_error.issue());
    }
    issues
}

impl VantageBodyError {
    pub(super) fn issue(&self) -> Issue {
        match self {
            Self::Missing => missing_body_issue(),
            Self::InvalidJson => json_invalid_issue(),
            Self::NotAnObject => model_attributes_issue(),
            Self::Body(source) => body_issue(source),
        }
    }
}

fn missing_body_issue() -> Issue {
    Issue {
        kind: "missing",
        loc: vec![LocPart::Field("body".to_owned())],
        msg: FIELD_REQUIRED.to_owned(),
    }
}

fn json_invalid_issue() -> Issue {
    Issue {
        kind: "json_invalid",
        loc: vec![LocPart::Field("body".to_owned())],
        msg: JSON_DECODE_ERROR.to_owned(),
    }
}

fn model_attributes_issue() -> Issue {
    Issue {
        kind: "model_attributes_type",
        loc: vec![LocPart::Field("body".to_owned())],
        msg: MODEL_ATTRIBUTES_MESSAGE.to_owned(),
    }
}

fn body_issue(source: &serde_path_to_error::Error<serde_json::Error>) -> Issue {
    if matches!(source.inner().classify(), Category::Syntax | Category::Eof) {
        return json_invalid_issue();
    }
    let message = source.inner().to_string();
    if let Some(issue) = field_message_issue(&message) {
        return issue;
    }
    value_issue(source, &message)
}

fn field_message_issue(message: &str) -> Option<Issue> {
    let (kind, field, detail) = if let Some(field) = quoted_field(message, "unknown field `") {
        ("extra_forbidden", field, EXTRA_FORBIDDEN_MESSAGE)
    } else if let Some(field) = quoted_field(message, "missing field `") {
        ("missing", field, FIELD_REQUIRED)
    } else {
        let field = empty_credential_field(message)?;
        ("value_error", field, EMPTY_CREDENTIAL_MESSAGE)
    };
    let loc = vec![LocPart::Field("body".to_owned()), LocPart::Field(field)];
    Some(Issue {
        kind,
        loc,
        msg: detail.to_owned(),
    })
}

fn value_issue(source: &serde_path_to_error::Error<serde_json::Error>, message: &str) -> Issue {
    let loc = body_loc(source.path());
    if message.starts_with("invalid type") {
        return Issue {
            kind: "string_type",
            loc,
            msg: STRING_TYPE_MESSAGE.to_owned(),
        };
    }
    Issue {
        kind: "value_error",
        loc,
        msg: format!("Value error, {message}"),
    }
}

fn quoted_field(message: &str, prefix: &str) -> Option<String> {
    let rest = message.strip_prefix(prefix)?;
    let (field, _rest) = rest.split_once('`')?;
    Some(field.to_owned())
}

// B3079's validation error names the credential it rejected; pydantic names the same field and wording
fn empty_credential_field(message: &str) -> Option<String> {
    let field = message.strip_suffix(EMPTY_CREDENTIAL_SUFFIX)?;
    if field == "api_key" || field == "integration_token" {
        return Some(field.to_owned());
    }
    None
}

fn body_loc(path: &serde_path_to_error::Path) -> Vec<LocPart> {
    let mut loc = vec![LocPart::Field("body".to_owned())];
    for segment in path {
        match segment {
            Segment::Seq { index } => loc.push(LocPart::Index(*index)),
            Segment::Map { key } => loc.push(LocPart::Field(key.clone())),
            Segment::Enum { variant } => loc.push(LocPart::Field(variant.clone())),
            Segment::Unknown => {}
        }
    }
    loc
}
