use betterlite_logging::python_json::dumps;
use betterlite_models::decisions::Json;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use thiserror::Error;

use super::api_boundaries::ApiLimitError;
use super::responses_ws_native::request::is_supplied;

#[derive(Debug, Error)]
pub enum FirstError {
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("First message is not valid JSON.")]
    Invalid(#[from] serde_json::Error),
    #[error("First message must be a response.create JSON object.")]
    WrongEvent,
    #[error(
        "No model provided. Supply ?model=<model> in the URL or include 'model' in the first response.create event."
    )]
    MissingModel,
}

impl FirstError {
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Limit(error) => error.fields().code,
            Self::Invalid(_) => "Invalid JSON in first message",
            Self::WrongEvent => "Invalid first message",
            Self::MissingModel => "No model provided",
        }
    }
}

#[derive(Deserialize)]
struct Event<'frame> {
    #[serde(rename = "type")]
    kind: String,
    model: Option<Json>,
    #[serde(borrow)]
    response: Option<&'frame RawValue>,
}

#[derive(Deserialize)]
struct Nested {
    model: Option<Json>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum Input {
    Text(String),
    Sequence(Vec<Json>),
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Hints {
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<Input>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
}

#[derive(Deserialize)]
struct Routing {
    #[serde(flatten)]
    hints: Hints,
    response: Option<Box<Self>>,
}

#[derive(Debug)]
pub struct FirstFrame {
    pub model: Option<Json>,
    pub hints: Hints,
}

impl FirstFrame {
    pub fn parse(raw: &RawValue) -> Result<Self, FirstError> {
        let text = raw.get();
        if !text.starts_with('{') {
            return Err(FirstError::WrongEvent);
        }
        let event: Event<'_> =
            serde_json::from_str(text).map_err(|_shape| FirstError::WrongEvent)?;
        if event.kind != "response.create" {
            return Err(FirstError::WrongEvent);
        }
        let model = event
            .response
            .filter(|value| value.get().starts_with('{'))
            .and_then(|value| serde_json::from_str::<Nested>(value.get()).ok())
            .and_then(|nested| nested.model)
            .filter(is_supplied)
            .or(event.model)
            .filter(is_supplied);
        // The second validation is advisory. One invalid field drops both hints.
        let hints = serde_json::from_str::<Routing>(text)
            .map(|record| {
                let mut selected = record.hints;
                if let Some(inner) = record.response {
                    selected.input = inner.hints.input.or(selected.input);
                    selected.previous_response_id = inner
                        .hints
                        .previous_response_id
                        .or(selected.previous_response_id);
                }
                selected
            })
            .unwrap_or_default();
        Ok(Self { model, hints })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Status {
    Integer(i64),
    Other(IgnoredAny),
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct Failure {
    pub status: Status,
    pub message: String,
}

impl Failure {
    #[must_use]
    pub const fn code(&self) -> i64 {
        match self.status {
            Status::Integer(value) => value,
            Status::Other(_) => 500,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    InvalidRequestError,
    RateLimitExceeded,
    ServerError,
}

#[derive(Serialize)]
struct Detail<'error> {
    #[serde(rename = "type")]
    kind: Kind,
    message: &'error str,
}

#[derive(Serialize)]
pub struct ErrorFrame<'error> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<i64>,
    error: Detail<'error>,
}

impl<'error> ErrorFrame<'error> {
    #[must_use]
    pub fn text(message: &'error str, status: Option<i64>) -> String {
        let kind = match status {
            Some(429) => Kind::RateLimitExceeded,
            None | Some(400..=499) => Kind::InvalidRequestError,
            Some(_) => Kind::ServerError,
        };
        let frame = Self {
            kind: "error",
            status,
            error: Detail { kind, message },
        };
        // The gateway transcript includes the separators and escapes of json.dumps.
        let encoded = serde_json::to_string(&frame).unwrap_or_default();
        serde_json::from_str::<Json>(&encoded).map_or(encoded, |value| dumps(&value))
    }
}
