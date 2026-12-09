use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::team_request_contracts::TeamContractError;
use betterlite_server_management::team_request_contracts::update::UpdateTeamRequest;
use serde::Serialize;

const DICTIONARY_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
const FIELD_REQUIRED: &str = "Field required";
const JSON_INVALID: &str = "JSON decode error";
const STRING_MESSAGE: &str = "Input should be a valid string";

#[derive(Serialize)]
struct ValidationBody<T> {
    detail: Vec<T>,
}

// FastAPI's request-validation issue: the oracle ignores only the input and url members.
#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<&'static str>,
    msg: &'static str,
    input: JsonData,
}

#[derive(Serialize)]
struct JsonIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 1],
    msg: &'static str,
}

#[derive(Serialize)]
struct ContractIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 1],
    msg: String,
}

#[cfg_attr(test, mutants::skip)]
fn issue(
    kind: &'static str,
    loc: Vec<&'static str>,
    msg: &'static str,
    input: JsonData,
) -> Response {
    let body = ValidationBody {
        detail: vec![ValidationIssue {
            kind,
            loc,
            msg,
            input,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

// The body was not JSON at all; FastAPI answers its json_invalid issue before any model runs.
#[cfg_attr(test, mutants::skip)]
fn invalid_json() -> Response {
    let body = ValidationBody {
        detail: vec![JsonIssue {
            kind: "json_invalid",
            loc: ["body"],
            msg: JSON_INVALID,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

// The contract rejected a body whose team_id decoded; the field issue FastAPI would name is not known here.
#[cfg_attr(test, mutants::skip)]
fn contract_error(error: &TeamContractError) -> Response {
    let body = ValidationBody {
        detail: vec![ContractIssue {
            kind: "value_error",
            loc: ["body"],
            msg: format!("Value error, {error}"),
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn decode(body: &[u8]) -> Result<UpdateTeamRequest, Box<Response>> {
    let value: JsonData =
        serde_json::from_slice(body).map_err(|_error| Box::new(invalid_json()))?;
    let JsonData::Object(fields) = &value else {
        return Err(Box::new(issue(
            "model_attributes_type",
            vec!["body"],
            DICTIONARY_MESSAGE,
            value.clone(),
        )));
    };
    match fields.get("team_id") {
        None => Err(Box::new(issue(
            "missing",
            vec!["body", "team_id"],
            FIELD_REQUIRED,
            value.clone(),
        ))),
        Some(JsonData::String(_)) => {
            UpdateTeamRequest::from_value(&value).map_err(|error| Box::new(contract_error(&error)))
        }
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => Err(Box::new(issue(
            "string_type",
            vec!["body", "team_id"],
            STRING_MESSAGE,
            value.clone(),
        ))),
    }
}
