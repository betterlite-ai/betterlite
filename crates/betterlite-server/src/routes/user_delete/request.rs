use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_models::decisions::Json;
use betterlite_server_management::user_delete::request::DeleteUserRequest;
use serde::Serialize;

#[derive(Serialize)]
struct ValidationBody {
    detail: [ValidationIssue; 1],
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

const BODY: [Location; 1] = [Location::Field("body")];
const BODY_JSON: [Location; 2] = [Location::Field("body"), Location::Index(0)];
const BODY_USER_IDS: [Location; 2] = [Location::Field("body"), Location::Field("user_ids")];

fn issue(kind: &'static str, loc: &[Location], msg: &'static str, input: Json) -> ValidationIssue {
    ValidationIssue {
        kind,
        loc: loc.to_vec(),
        msg,
        input,
    }
}

pub(super) fn decode(body: &[u8]) -> Result<DeleteUserRequest, Box<Response>> {
    let Ok(value) = serde_json::from_slice::<Json>(body) else {
        let invalid = issue("json_invalid", &BODY_JSON, "JSON decode error", Json::Null);
        return Err(unprocessable(invalid));
    };
    DeleteUserRequest::from_value(&value).map_or_else(|_| Err(unprocessable(issue_for(&value))), Ok)
}

// the pydantic issue for whichever part of user_ids the loader refused
fn issue_for(value: &Json) -> ValidationIssue {
    let Json::Object(fields) = value else {
        return issue(
            "model_attributes_type",
            &BODY,
            "Input should be a valid dictionary or object to extract fields from",
            value.clone(),
        );
    };
    let Some(raw) = fields.get("user_ids") else {
        return issue("missing", &BODY_USER_IDS, "Field required", value.clone());
    };
    let Json::List(items) = raw else {
        return issue(
            "list_type",
            &BODY_USER_IDS,
            "Input should be a valid list",
            raw.clone(),
        );
    };
    let Some((index, item)) = items
        .iter()
        .enumerate()
        .find(|(_, item)| !matches!(item, Json::Text(_)))
    else {
        return issue(
            "model_attributes_type",
            &BODY,
            "Input should be a valid dictionary or object to extract fields from",
            value.clone(),
        );
    };
    let mut loc = BODY_USER_IDS.to_vec();
    loc.push(Location::Index(index));
    issue(
        "string_type",
        &loc,
        "Input should be a valid string",
        item.clone(),
    )
}

fn unprocessable(problem: ValidationIssue) -> Box<Response> {
    Box::new(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            AxumJson(ValidationBody { detail: [problem] }),
        )
            .into_response(),
    )
}
