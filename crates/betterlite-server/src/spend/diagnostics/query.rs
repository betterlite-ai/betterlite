use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, TimeZone as _, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::Number;
use serde_json::error::Category;
use serde_path_to_error::Segment;
use speedate::{Date, DateTime as SpeedateDateTime, DateTimeConfig, TimeConfig, TimestampUnit};
use thiserror::Error;

const BODY: &str = "body";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const MODEL_GROUP_PARAM: &str = "model_group";
const START_DATE_PARAM: &str = "start_date";
const END_DATE_PARAM: &str = "end_date";
const START_TIME_FIELD: &str = "startTime";
const END_TIME_FIELD: &str = "endTime";

// the two required-for-chart date strings and the required model group, read as plain query strings
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ChartQuery {
    pub model_group: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

// Starlette's query_params.get returns the last value of a repeated parameter
#[must_use]
pub fn decode_chart_query(raw: &[u8]) -> ChartQuery {
    let mut values: BTreeMap<String, String> = form_urlencoded::parse(raw).into_owned().collect();
    ChartQuery {
        model_group: values.remove(MODEL_GROUP_PARAM),
        start_date: values.remove(START_DATE_PARAM),
        end_date: values.remove(END_DATE_PARAM),
    }
}

// GlobalEndUsersSpend: the nullable key and the two nullable timestamps
#[derive(Debug, Default)]
pub struct EndUserSpendBody {
    pub api_key: Option<SecretString>,
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
}

impl PartialEq for EndUserSpendBody {
    fn eq(&self, other: &Self) -> bool {
        self.start_time == other.start_time
            && self.end_time == other.end_time
            && same_api_key(self.api_key.as_ref(), other.api_key.as_ref())
    }
}

fn same_api_key(left_key: Option<&SecretString>, right_key: Option<&SecretString>) -> bool {
    match (left_key, right_key) {
        (None, None) => true,
        (Some(left), Some(right)) => left.expose_secret() == right.expose_secret(),
        (None, Some(_)) | (Some(_), None) => false,
    }
}

// the body as JSON carries a string, number or null per timestamp, and a string key
#[derive(Deserialize)]
struct RawEndUserSpendBody {
    #[serde(default)]
    api_key: Option<SecretString>,
    #[serde(default, rename = "startTime")]
    start_time: Option<TimeInput>,
    #[serde(default, rename = "endTime")]
    end_time: Option<TimeInput>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TimeInput {
    Text(String),
    Number(Number),
}

// pydantic reads a datetime from an ISO string, a date, a numeric epoch or null
fn optional_time(
    time: Option<TimeInput>,
    field: &'static str,
) -> Result<Option<DateTime<Utc>>, BodyError> {
    let Some(value) = time else {
        return Ok(None);
    };
    parse_time(value).map(Some).map_err(|source| BodyError {
        issue_type: "value_error",
        loc: vec![BODY.to_owned(), field.to_owned()],
        msg: source.to_string(),
    })
}

fn parse_time(input: TimeInput) -> Result<DateTime<Utc>, speedate::ParseError> {
    let text = match input {
        TimeInput::Text(text) => text,
        TimeInput::Number(number) => number.to_string(),
    };
    let config = DateTimeConfig {
        timestamp_unit: TimestampUnit::Infer,
        time_config: TimeConfig::default(),
    };
    let parsed = SpeedateDateTime::parse_str_with_config(&text, &config).or_else(|_source| {
        let date = Date::parse_str(&text)?;
        SpeedateDateTime::parse_str_with_config(&format!("{date}T00:00:00"), &config)
    })?;
    let nanoseconds = parsed
        .time
        .microsecond
        .checked_mul(1_000)
        .ok_or(speedate::ParseError::TimeTooLarge)?;
    Utc.timestamp_opt(parsed.timestamp_tz(), nanoseconds)
        .single()
        .ok_or(speedate::ParseError::TimeTooLarge)
}

// FastAPI's request validation error: one issue with the path into the body that failed
#[derive(Debug, Error, PartialEq, Eq, Serialize)]
#[error("{msg}")]
pub struct BodyError {
    #[serde(rename = "type")]
    issue_type: &'static str,
    loc: Vec<String>,
    msg: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [BodyError; 1],
}

fn body_issue(error: &serde_path_to_error::Error<serde_json::Error>) -> BodyError {
    if matches!(error.inner().classify(), Category::Syntax | Category::Eof) {
        return BodyError {
            issue_type: "json_invalid",
            loc: vec![BODY.to_owned()],
            msg: JSON_DECODE_ERROR.to_owned(),
        };
    }
    let mut loc = vec![BODY.to_owned()];
    for segment in error.path() {
        match segment {
            Segment::Seq { .. } | Segment::Unknown => {}
            Segment::Map { key } => loc.push(key.clone()),
            Segment::Enum { variant } => loc.push(variant.clone()),
        }
    }
    BodyError {
        issue_type: "value_error",
        loc,
        msg: error.inner().to_string(),
    }
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        let body = ValidationBody { detail: [self] };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}

// FastAPI reads an empty or null body as no model, and every other body as JSON
pub fn decode_end_users_body(bytes: &[u8]) -> Result<EndUserSpendBody, BodyError> {
    if bytes.is_empty() || bytes.trim_ascii() == b"null" {
        return Ok(EndUserSpendBody::default());
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let raw: RawEndUserSpendBody =
        serde_path_to_error::deserialize(&mut deserializer).map_err(|error| body_issue(&error))?;
    deserializer.end().map_err(|_trailing| BodyError {
        issue_type: "json_invalid",
        loc: vec![BODY.to_owned()],
        msg: JSON_DECODE_ERROR.to_owned(),
    })?;
    Ok(EndUserSpendBody {
        api_key: raw.api_key,
        start_time: optional_time(raw.start_time, START_TIME_FIELD)?,
        end_time: optional_time(raw.end_time, END_TIME_FIELD)?,
    })
}

#[derive(Debug, PartialEq)]
pub enum DecodedSpendDiagnostics {
    ChartQuery(ChartQuery),
    EndUsersBody(Result<EndUserSpendBody, BodyError>),
}

// the fuzz target and the corpus replay name the payload on the first line
#[must_use]
pub fn decode_spend_diagnostics(bytes: &[u8]) -> Option<DecodedSpendDiagnostics> {
    let mut parts = bytes.splitn(2, |byte| *byte == b'\n');
    let tag = parts.next()?;
    let raw = parts.next().unwrap_or_default();
    match tag {
        b"chart" => Some(DecodedSpendDiagnostics::ChartQuery(decode_chart_query(raw))),
        b"body" => Some(DecodedSpendDiagnostics::EndUsersBody(
            decode_end_users_body(raw),
        )),
        _ => None,
    }
}
