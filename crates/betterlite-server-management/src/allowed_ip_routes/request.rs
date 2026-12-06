use axum::Json;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use betterlite_config::sections::settings::JsonValue;
use serde::Serialize;
use thiserror::Error;

const BODY: &str = "body";
const IP: &str = "ip";
const FIELD_REQUIRED: &str = "Field required";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const STRING_TYPE: &str = "string_type";
const STRING_MESSAGE: &str = "Input should be a valid string";
const OBJECT_TYPE: &str = "model_attributes_type";
const OBJECT_MESSAGE: &str = "Input should be a valid dictionary or object to extract fields from";

// LiteLLM's IPAddress: an ordinary string, with no IP or CIDR validation, trimming or canonicalization
#[derive(Debug, PartialEq, Eq)]
pub struct AllowedIpRequest {
    pub ip: String,
}

#[derive(Debug, Error, Serialize)]
#[error("{msg}")]
pub struct BodyError {
    #[serde(rename = "type")]
    issue_type: &'static str,
    loc: Vec<&'static str>,
    msg: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [BodyError; 1],
}

impl BodyError {
    fn missing_body() -> Self {
        Self {
            issue_type: "missing",
            loc: vec![BODY],
            msg: FIELD_REQUIRED.to_owned(),
        }
    }

    fn json_invalid() -> Self {
        Self {
            issue_type: "json_invalid",
            loc: vec![BODY],
            msg: JSON_DECODE_ERROR.to_owned(),
        }
    }

    fn missing_field(field: &'static str) -> Self {
        Self {
            issue_type: "missing",
            loc: vec![BODY, field],
            msg: FIELD_REQUIRED.to_owned(),
        }
    }

    fn object_required() -> Self {
        Self {
            issue_type: OBJECT_TYPE,
            loc: vec![BODY],
            msg: OBJECT_MESSAGE.to_owned(),
        }
    }

    fn string_type() -> Self {
        Self {
            issue_type: STRING_TYPE,
            loc: vec![BODY, IP],
            msg: STRING_MESSAGE.to_owned(),
        }
    }
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        let body = ValidationBody { detail: [self] };
        (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
    }
}

// FastAPI reads an empty body as missing, hands a non-JSON content type to pydantic as raw bytes, and parses JSON where duplicate keys keep the last value
pub fn decode_allowed_ip_request(
    content_type: Option<&HeaderValue>,
    bytes: &[u8],
) -> Result<AllowedIpRequest, BodyError> {
    if bytes.is_empty() {
        return Err(BodyError::missing_body());
    }
    if !reads_as_json(content_type) {
        return Err(BodyError::object_required());
    }
    let value: JsonValue = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_error) => return Err(BodyError::json_invalid()),
    };
    let JsonValue::Object(mut fields) = value else {
        return Err(BodyError::object_required());
    };
    match fields.remove(IP) {
        Some(JsonValue::String(ip)) => Ok(AllowedIpRequest { ip }),
        Some(_other) => Err(BodyError::string_type()),
        None => Err(BodyError::missing_field(IP)),
    }
}

// FastAPI's test of the content type, with LiteLLM's strict_content_type=False: an absent or empty header parses JSON, and so does an application/*+json subtype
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
