use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::list_api::plan::query::decode_list_query;
use crate::organization_read::request::RequestValidationError;

pub const END_USER_ID_PARAM: &str = "end_user_id";

const INT_TYPE: &str = "int_parsing";
const INTEGER_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";

// FastAPI validates the required query parameter before the handler runs, so a missing one is a 422
pub fn decode_info(raw_query: Option<&str>) -> Result<String, RequestValidationError> {
    let values = decode_list_query(raw_query.unwrap_or_default().as_bytes()).last_value;
    values
        .get(END_USER_ID_PARAM)
        .cloned()
        .ok_or(RequestValidationError::MissingQuery {
            parameter: END_USER_ID_PARAM,
        })
}

// FastAPI's int_parsing issue for one query parameter, with the raw text the caller sent
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct QueryIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: &'static str,
    input: String,
}

impl QueryIssue {
    #[must_use]
    pub fn integer(parameter: &'static str, input: &str) -> Self {
        Self {
            kind: INT_TYPE,
            loc: ["query", parameter],
            msg: INTEGER_MESSAGE,
            input: input.to_owned(),
        }
    }
}

// FastAPI reports every validation issue of one request in a single 422 detail list
#[derive(Debug, PartialEq, Eq)]
pub struct CustomerQueryError {
    issues: Vec<QueryIssue>,
}

impl CustomerQueryError {
    #[must_use]
    pub fn from_issues(issues: Vec<QueryIssue>) -> Self {
        Self { issues }
    }
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<QueryIssue>,
}

impl IntoResponse for CustomerQueryError {
    fn into_response(self) -> Response {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ValidationBody {
                detail: self.issues,
            }),
        )
            .into_response()
    }
}
