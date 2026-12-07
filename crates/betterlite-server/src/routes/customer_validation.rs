use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::proxy_request_contracts::ContractError;
use serde::Serialize;

const INVALID_BODY: &str = "JSON decode error";

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    issue_type: &'static str,
    loc: [&'static str; 1],
    msg: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
}

// FastAPI answers a body that is not JSON with the json_invalid issue before any model sees it.
pub(crate) fn decode_json(body: &[u8]) -> Result<JsonValue, Box<Response>> {
    serde_json::from_slice(body)
        .map_err(|_error| Box::new(validation_error("json_invalid", INVALID_BODY.to_owned())))
}

// FastAPI's RequestValidationError body: one issue under the body location.
pub(crate) fn validation_error(kind: &'static str, message: String) -> Response {
    let issue = ValidationIssue {
        issue_type: kind,
        loc: ["body"],
        msg: message,
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: [issue] }),
    )
        .into_response()
}

pub(crate) fn contract_message(error: ContractError) -> String {
    match error {
        ContractError::Validation { message } => message,
        ContractError::Decode { source } => source.to_string(),
    }
}
