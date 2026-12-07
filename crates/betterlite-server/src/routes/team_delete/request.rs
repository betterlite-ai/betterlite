use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_models::decisions::Json;
use betterlite_server_management::member_request_contracts::team::DeleteTeamRequest;
use serde::Serialize;

// FastAPI renders the body it could not validate as a list of issue objects, and B8412's contract keeps only the message
#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<Location>,
    msg: &'static str,
    input: Json,
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Location {
    Field(&'static str),
    Index(usize),
}

const BODY: &[Location] = &[Location::Field("body")];
const BODY_TEAM_IDS: &[Location] = &[Location::Field("body"), Location::Field("team_ids")];

fn issue(kind: &'static str, loc: &[Location], msg: &'static str, input: Json) -> ValidationIssue {
    ValidationIssue {
        kind,
        loc: loc.to_vec(),
        msg,
        input,
    }
}

fn unprocessable(problem: ValidationIssue) -> Response {
    let body = ValidationBody {
        detail: vec![problem],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, AxumJson(body)).into_response()
}

pub(super) fn decode(body: &[u8]) -> Result<DeleteTeamRequest, Response> {
    let value: Json = serde_json::from_slice(body).map_err(|_| unprocessable(invalid_json()))?;
    match DeleteTeamRequest::from_value(&value) {
        Ok(request) => Ok(request),
        Err(_) => Err(unprocessable(issue_for(&value))),
    }
}

// the four shapes DeleteTeamRequest.team_ids rejects, in pydantic's own issue types and locations
fn issue_for(value: &Json) -> ValidationIssue {
    let Json::Object(fields) = value else {
        return issue(
            "model_attributes_type",
            BODY,
            "Input should be a valid dictionary or object to extract fields from",
            value.clone(),
        );
    };
    let Some(raw) = fields.get("team_ids") else {
        return issue("missing", BODY_TEAM_IDS, "Field required", value.clone());
    };
    let Json::List(items) = raw else {
        return issue(
            "list_type",
            BODY_TEAM_IDS,
            "Input should be a valid list",
            raw.clone(),
        );
    };
    let not_text = items
        .iter()
        .enumerate()
        .find(|(_, item)| !matches!(item, Json::Text(_)));
    let Some((index, item)) = not_text else {
        return issue(
            "model_attributes_type",
            BODY,
            "Input should be a valid dictionary or object to extract fields from",
            value.clone(),
        );
    };
    let loc = vec![
        Location::Field("body"),
        Location::Field("team_ids"),
        Location::Index(index),
    ];
    issue(
        "string_type",
        &loc,
        "Input should be a valid string",
        item.clone(),
    )
}

fn invalid_json() -> ValidationIssue {
    issue(
        "json_invalid",
        &[Location::Field("body"), Location::Index(0)],
        "JSON decode error",
        Json::Null,
    )
}
