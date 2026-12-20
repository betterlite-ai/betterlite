use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_models::decisions::Json;
use form_urlencoded::parse;
use indexmap::IndexMap;
use serde::Serialize;

use crate::organization_read::filter::ListFilter;

// FastAPI's query parsing: a repeated name keeps its last value, a bare name is the empty string
fn last_query_value(raw_query: Option<&str>, wanted: &str) -> Option<String> {
    let mut found: Option<String> = None;
    if let Some(raw) = raw_query {
        for (name, value) in parse(raw.as_bytes()) {
            if name == wanted {
                found = Some(value.into_owned());
            }
        }
    }
    found
}

// FastAPI validates the required query before the handler runs, so a missing id is a 422
pub fn decode_info_query(raw_query: Option<&str>) -> Result<String, RequestValidationError> {
    last_query_value(raw_query, "organization_id").ok_or(RequestValidationError::MissingQuery {
        parameter: "organization_id",
    })
}

#[must_use]
pub fn decode_list_query(raw_query: Option<&str>) -> ListFilter {
    let organization_id = last_query_value(raw_query, "org_id");
    let organization_alias = last_query_value(raw_query, "org_alias");
    ListFilter::from_query(organization_id.as_deref(), organization_alias.as_deref())
}

pub struct OrganizationRequest {
    pub organizations: Vec<String>,
}

impl OrganizationRequest {
    // OrganizationRequest's pydantic validation, in FastAPI's 422 shapes
    pub fn decode(value: &Json) -> Result<Self, RequestValidationError> {
        let Json::Object(fields) = value else {
            return Err(RequestValidationError::ModelAttributes {
                input: value.clone(),
            });
        };
        let Some(raw) = fields.get("organizations") else {
            return Err(RequestValidationError::MissingOrganizations {
                input: value.clone(),
            });
        };
        let Json::List(items) = raw else {
            return Err(RequestValidationError::NotList { input: raw.clone() });
        };
        let mut organizations: Vec<String> = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            match item {
                Json::Text(organization_id) => organizations.push(organization_id.clone()),
                non_text @ (Json::Null
                | Json::Bool(_)
                | Json::Number(_)
                | Json::List(_)
                | Json::Object(_)) => {
                    return Err(RequestValidationError::NotString {
                        index,
                        input: non_text.clone(),
                    });
                }
            }
        }
        Ok(Self { organizations })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RequestValidationError {
    MissingQuery { parameter: &'static str },
    MissingBody,
    InvalidJson { message: String },
    ModelAttributes { input: Json },
    MissingOrganizations { input: Json },
    NotList { input: Json },
    NotString { index: usize, input: Json },
}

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
const BODY_ORGANIZATIONS: &[Location] =
    &[Location::Field("body"), Location::Field("organizations")];

fn issue(kind: &'static str, loc: &[Location], msg: &'static str, input: Json) -> ValidationIssue {
    ValidationIssue {
        kind,
        loc: loc.to_vec(),
        msg,
        input,
    }
}

fn invalid_json(message: String) -> ValidationIssue {
    let mut context = IndexMap::new();
    context.insert("error".to_owned(), Json::Text(message));
    issue(
        "json_invalid",
        &[Location::Field("body"), Location::Index(0)],
        "JSON decode error",
        Json::Object(context),
    )
}

fn unprocessable(problem: ValidationIssue) -> Response {
    let body = ValidationBody {
        detail: vec![problem],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, AxumJson(body)).into_response()
}

impl IntoResponse for RequestValidationError {
    fn into_response(self) -> Response {
        let problem = match self {
            Self::MissingQuery { parameter } => issue(
                "missing",
                &[Location::Field("query"), Location::Field(parameter)],
                "Field required",
                Json::Null,
            ),
            Self::MissingBody => issue("missing", BODY, "Field required", Json::Null),
            Self::InvalidJson { message } => invalid_json(message),
            Self::ModelAttributes { input } => issue(
                "model_attributes_type",
                BODY,
                "Input should be a valid dictionary or object to extract fields from",
                input,
            ),
            Self::MissingOrganizations { input } => {
                issue("missing", BODY_ORGANIZATIONS, "Field required", input)
            }
            Self::NotList { input } => issue(
                "list_type",
                BODY_ORGANIZATIONS,
                "Input should be a valid list",
                input,
            ),
            Self::NotString { index, input } => issue(
                "string_type",
                &[
                    Location::Field("body"),
                    Location::Field("organizations"),
                    Location::Index(index),
                ],
                "Input should be a valid string",
                input,
            ),
        };
        unprocessable(problem)
    }
}
