use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

pub const EXPIRED_MESSAGE: &str =
    "This request could not be executed before the completion window expired.";
pub const EXPIRED_CODE: &str = "batch_expired";
pub const REQUEST_ID_PREFIX: &str = "req_";
pub const RESULT_ID_PREFIX: &str = "batch_req_";
pub const ID_HEX_LENGTH: usize = 24;

// batch_error: a ProxyException whose type names a client mistake below 500 and a server one at or above
#[must_use]
pub fn batch_error(status_code: i64, message: &str) -> ProxyException {
    let error_type = if status_code < 500 {
        "invalid_request_error".to_owned()
    } else {
        ProxyErrorTypes::InternalServerError.to_string()
    };
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type,
        param: None,
        code: ExceptionCode::Status(status_code),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// The route handler turns ProxyException.code back into the HTTP status; non-numeric codes answer 500
#[must_use]
pub fn proxy_exception_status(exception: &ProxyException) -> i64 {
    match exception.code.parse::<i64>() {
        Ok(status) => status,
        Err(_) => 500,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowFailure {
    pub status_code: Option<i64>,
    pub error_type: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowErrorDetail {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: String,
    pub param: Option<String>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowErrorEnvelope {
    pub error: RowErrorDetail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowError {
    pub status_code: i64,
    pub body: RowErrorEnvelope,
}

// _status_code_of and _error_body: a failure without an integer status answers 500, and the body keeps
// the failure's own class name with param and code unset
#[must_use]
pub fn row_error(failure: &RowFailure) -> RowError {
    RowError {
        status_code: failure.status_code.unwrap_or(500),
        body: RowErrorEnvelope {
            error: RowErrorDetail {
                message: failure.message.clone(),
                error_type: failure.error_type.clone(),
                param: None,
                code: None,
            },
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowOutcome {
    pub custom_id: String,
    pub status_code: i64,
    pub body: JsonObject,
    pub succeeded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredRow {
    pub custom_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultRow {
    Outcome(RowOutcome),
    Expired(ExpiredRow),
}

impl ResultRow {
    #[must_use]
    pub fn custom_id(&self) -> &str {
        match self {
            Self::Outcome(row) => &row.custom_id,
            Self::Expired(row) => &row.custom_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResultResponse {
    pub status_code: i64,
    pub request_id: String,
    pub body: JsonObject,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LineError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResultLine {
    pub id: String,
    pub custom_id: String,
    pub response: Option<ResultResponse>,
    pub error: Option<LineError>,
}

// _line_response: uuid4().hex[:24] names each executed row's request id
#[must_use]
pub fn line_response(row: &ResultRow) -> Option<ResultResponse> {
    match row {
        ResultRow::Outcome(outcome) => Some(ResultResponse {
            status_code: outcome.status_code,
            request_id: format!(
                "{REQUEST_ID_PREFIX}{}",
                Uuid::new_v4()
                    .simple()
                    .to_string()
                    .chars()
                    .take(ID_HEX_LENGTH)
                    .collect::<String>()
            ),
            body: outcome.body.clone(),
        }),
        ResultRow::Expired(_) => None,
    }
}

#[must_use]
pub fn line_error(row: &ResultRow) -> Option<LineError> {
    match row {
        ResultRow::Outcome(_) => None,
        ResultRow::Expired(_) => Some(LineError {
            code: EXPIRED_CODE.to_owned(),
            message: EXPIRED_MESSAGE.to_owned(),
        }),
    }
}

// _result_line: the line id is drawn before its response, so an executed row draws two fresh ids
#[must_use]
pub fn result_line(row: &ResultRow) -> ResultLine {
    ResultLine {
        id: format!(
            "{RESULT_ID_PREFIX}{}",
            Uuid::new_v4()
                .simple()
                .to_string()
                .chars()
                .take(ID_HEX_LENGTH)
                .collect::<String>()
        ),
        custom_id: row.custom_id().to_owned(),
        response: line_response(row),
        error: line_error(row),
    }
}

#[derive(Debug, Error)]
pub enum ResponseBodyError {
    #[error("the router answer could not be encoded as JSON")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("Batch rows must return a single response object, got {kind}")]
    NotAnObject { kind: &'static str },
}

impl ResponseBodyError {
    // _dump always raises a TypeError; the runner records its class name as the row's error type
    #[must_use]
    pub const fn error_type(&self) -> &'static str {
        match self {
            Self::Encode { .. } | Self::NotAnObject { .. } => "TypeError",
        }
    }
}

// _dump: a router answer is one JSON object; anything else is the TypeError a row reports as failed.
// The kind is Python's type(x).__name__ for the value, which the source puts in the message.
pub fn response_body<Response>(response: &Response) -> Result<JsonObject, ResponseBodyError>
where
    Response: Serialize + ?Sized,
{
    let encoded =
        serde_json::to_vec(response).map_err(|source| ResponseBodyError::Encode { source })?;
    let value = serde_json::from_slice::<Json>(&encoded)
        .map_err(|source| ResponseBodyError::Encode { source })?;
    match value {
        Json::Object(body) => Ok(body),
        Json::Null => Err(ResponseBodyError::NotAnObject { kind: "NoneType" }),
        Json::Bool(_) => Err(ResponseBodyError::NotAnObject { kind: "bool" }),
        Json::Number(number) => Err(ResponseBodyError::NotAnObject {
            kind: if number.is_f64() { "float" } else { "int" },
        }),
        Json::Text(_) => Err(ResponseBodyError::NotAnObject { kind: "str" }),
        Json::List(_) => Err(ResponseBodyError::NotAnObject { kind: "list" }),
    }
}
