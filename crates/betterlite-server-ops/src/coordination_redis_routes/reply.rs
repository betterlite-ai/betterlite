use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use serde::Serialize;

use crate::coordination_redis_routes::settings::{CoordinationSettings, SettingsDecodeError};

pub const ADMIN_REQUIRED: &str = "Only proxy admins can manage coordination Redis settings";

pub const SUCCESS_MESSAGE: &str =
    "Coordination Redis settings updated successfully. Restart the proxy to apply them.";

const FIELD_REQUIRED: &str = "Field required";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const DICT_TYPE_MESSAGE: &str = "Input should be a valid dictionary";
const MODEL_ATTRIBUTES_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";

#[derive(Serialize)]
pub struct SettingsResponse {
    pub values: JsonValue,
    pub fields: Vec<JsonValue>,
    pub source: Option<&'static str>,
}

#[derive(Serialize)]
pub struct TestResponse {
    pub status: &'static str,
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct SaveResponse {
    pub message: &'static str,
    pub status: &'static str,
    pub settings: JsonValue,
}

#[derive(Serialize)]
struct ErrorDetail<'text> {
    error: &'text str,
}

#[derive(Serialize)]
struct ObjectDetail<'text> {
    detail: ErrorDetail<'text>,
}

#[derive(Serialize)]
struct TextDetail {
    detail: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: &'static [&'static str],
    msg: &'static str,
}

// FastAPI answers a bad CoordinationRedisSettingsRequest body with one issue.
#[derive(Debug, PartialEq, Eq)]
pub enum BodyError {
    MissingBody,
    InvalidJson,
    BodyNotAnObject,
    MissingSettings,
    SettingsNotAnObject,
}

// B1652 decodes the body; the route names the FastAPI issue each failure maps to.
pub fn decode_settings(
    body: &[u8],
    settings: &dyn CoordinationSettings,
) -> Result<JsonValue, BodyError> {
    if body.is_empty() {
        return Err(BodyError::MissingBody);
    }
    settings.decode(body).map_err(|error| match error {
        SettingsDecodeError::InvalidJson => BodyError::InvalidJson,
        SettingsDecodeError::NotAnObject => BodyError::BodyNotAnObject,
        SettingsDecodeError::MissingSettings => BodyError::MissingSettings,
        SettingsDecodeError::SettingsNotAnObject => BodyError::SettingsNotAnObject,
    })
}

pub fn forbidden() -> Response {
    object_detail(StatusCode::FORBIDDEN, ADMIN_REQUIRED)
}

pub fn object_detail(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(ObjectDetail {
            detail: ErrorDetail { error: message },
        }),
    )
        .into_response()
}

pub fn text_failure(message: &str) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(TextDetail {
            detail: message.to_owned(),
        }),
    )
        .into_response()
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        let body = ValidationBody {
            detail: vec![self.issue()],
        };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}

impl BodyError {
    const fn issue(&self) -> ValidationIssue {
        match self {
            Self::MissingBody => ValidationIssue {
                kind: "missing",
                loc: &["body"],
                msg: FIELD_REQUIRED,
            },
            Self::BodyNotAnObject => ValidationIssue {
                kind: "model_attributes_type",
                loc: &["body"],
                msg: MODEL_ATTRIBUTES_MESSAGE,
            },
            Self::MissingSettings => ValidationIssue {
                kind: "missing",
                loc: &["body", "settings"],
                msg: FIELD_REQUIRED,
            },
            Self::SettingsNotAnObject => ValidationIssue {
                kind: "dict_type",
                loc: &["body", "settings"],
                msg: DICT_TYPE_MESSAGE,
            },
            Self::InvalidJson => ValidationIssue {
                kind: "json_invalid",
                loc: &["body"],
                msg: JSON_DECODE_ERROR,
            },
        }
    }
}
