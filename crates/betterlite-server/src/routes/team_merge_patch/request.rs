use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_server_management::team_merge_patch::error::TeamMergePatchError;
use betterlite_server_management::team_request_contracts::update::PatchTeamRequest;
use betterlite_server_management::team_request_contracts::{
    DecodeError, TeamContractError, decode_team_request,
};
use serde::Serialize;

mod tests;

const DICTIONARY_MESSAGE: &str =
    "Input should be a valid dictionary or object to extract fields from";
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

// The adapter's answer to a rejected body: a FastAPI validation response or a failure the exception handler projects.
pub(super) enum BodyError {
    Validation(Box<Response>),
    Failure(TeamMergePatchError),
}

#[cfg_attr(test, mutants::skip)]
fn issue(
    kind: &'static str,
    loc: Vec<&'static str>,
    msg: &'static str,
    input: &JsonData,
) -> Response {
    let body = ValidationBody {
        detail: vec![ValidationIssue {
            kind,
            loc,
            msg,
            input: JsonData::clone(input),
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

// B1231's fuzzed loader owns the bytes: it bounds size and depth and parses the document, so no route parser runs.
#[cfg_attr(test, mutants::skip)]
pub(super) fn decode(body: &[u8]) -> Result<PatchTeamRequest, BodyError> {
    let decoded = match decode_team_request(body) {
        Ok(decoded) => decoded,
        Err(error) => return Err(decode_error(&error)),
    };
    let value = decoded.json;
    let JsonData::Object(fields) = &value else {
        return Err(BodyError::Validation(Box::new(issue(
            "model_attributes_type",
            vec!["body"],
            DICTIONARY_MESSAGE,
            &value,
        ))));
    };
    match fields.get("team_id") {
        None | Some(JsonData::Null | JsonData::String(_)) => PatchTeamRequest::from_value(&value)
            .map_err(|error| BodyError::Validation(Box::new(contract_error(&error)))),
        Some(
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_),
        ) => Err(BodyError::Validation(Box::new(issue(
            "string_type",
            vec!["body", "team_id"],
            STRING_MESSAGE,
            &value,
        )))),
    }
}

// A malformed document is FastAPI's json_invalid issue; the loader's size and depth bounds are the uncaught failures LiteLLM's merge raises.
#[cfg_attr(test, mutants::skip)]
fn decode_error(error: &DecodeError) -> BodyError {
    let message = error.to_string();
    match error {
        DecodeError::Document(_) | DecodeError::Bounded(PrivateJsonError::Decode(_)) => {
            BodyError::Validation(Box::new(invalid_json()))
        }
        DecodeError::NotAnObject => BodyError::Validation(Box::new(issue(
            "model_attributes_type",
            vec!["body"],
            DICTIONARY_MESSAGE,
            &JsonData::Null,
        ))),
        DecodeError::Bounded(
            PrivateJsonError::TooLarge(..)
            | PrivateJsonError::TooDeep(..)
            | PrivateJsonError::InvalidPath(_)
            | PrivateJsonError::Directory(..)
            | PrivateJsonError::DirectoryMode(..)
            | PrivateJsonError::DirectoryTighten(..)
            | PrivateJsonError::Stage(..)
            | PrivateJsonError::Commit(..)
            | PrivateJsonError::Discard(..)
            | PrivateJsonError::Overwrite(..)
            | PrivateJsonError::Encode(_)
            | PrivateJsonError::WorkerUnavailable(_)
            | PrivateJsonError::Worker(_)
            | PrivateJsonError::WorkerStopped,
        ) => BodyError::Failure(TeamMergePatchError::failure(None, &message)),
    }
}
