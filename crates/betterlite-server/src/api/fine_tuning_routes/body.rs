mod fields;
mod hyperparameters;
pub mod job;
pub(crate) mod payload;
pub(crate) mod query;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, JsonBoundary,
};
use betterlite_core::api::request_body::{ParsedJson, parse_json_bytes};
use serde::Serialize;

use self::job::{CreateRequestError, FineTuningJobCreate};

const FIELD_REQUIRED: &str = "Field required";
const STRING_MESSAGE: &str = "Input should be a valid string";
const INTEGER_MESSAGE: &str = "Input should be a valid integer";
const INTEGER_PARSING_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";
const OBJECT_MESSAGE: &str = "Input should be an object";
const MODEL_ATTRIBUTES_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
const FLOAT_MESSAGE: &str = "Input should be a valid number";
const LIST_MESSAGE: &str = "Input should be a valid list";
const CREATE_LITERAL_MESSAGE: &str = "Input should be 'openai', 'azure' or 'vertex_ai'";
const READ_LITERAL_MESSAGE: &str = "Input should be 'openai' or 'azure'";
const JSON_DECODE_MESSAGE: &str = "JSON decode error";
const DECLARED_FIELDS: [&str; 8] = [
    "model",
    "training_file",
    "hyperparameters",
    "suffix",
    "validation_file",
    "integrations",
    "seed",
    "custom_llm_provider",
];

#[derive(Debug, Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<JsonValue>,
    msg: &'static str,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<Issue>,
}

pub fn decode_fine_tuning_create(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<FineTuningJobCreate, CreateRequestError> {
    let checked = limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }));
    if let Err(ApiLimitError::JsonTooLarge { observed, limit }) = checked {
        return Err(CreateRequestError::TooLarge { observed, limit });
    }
    match parse_json_bytes(bytes) {
        ParsedJson::Object(fields) => job::build(fields.into_iter().collect()),
        ParsedJson::NotObject => Err(CreateRequestError::NotAnObject),
        ParsedJson::Invalid => Err(CreateRequestError::InvalidJson),
    }
}

fn validation_response(issues: Vec<Issue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: issues }),
    )
        .into_response()
}

fn issue(kind: &'static str, loc: &[&str], msg: &'static str) -> Issue {
    Issue {
        kind,
        loc: loc
            .iter()
            .map(|part| JsonValue::String((*part).to_owned()))
            .collect(),
        msg,
    }
}

fn indexed_issue(kind: &'static str, name: &str, index: usize, msg: &'static str) -> Issue {
    let mut problem = issue(kind, &["body", name], msg);
    problem
        .loc
        .push(JsonValue::Number(serde_json::Number::from(index)));
    problem
}
