use axum::Json as AxumJson;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_models::decisions::Json;
use form_urlencoded::parse;
use indexmap::IndexMap;
use serde::Serialize;

use crate::organization_read::filter::ListFilter;

// FastAPI's required query parameter: last value wins, a bare name is the empty string
pub struct InfoQuery {
    pub organization_id: String,
}

#[must_use]
pub fn decode_info_query(raw_query: Option<&str>) -> Result<InfoQuery, RequestValidationError> {
    let mut organization_id: Option<String> = None;
    if let Some(raw) = raw_query {
        for (name, value) in parse(raw.as_bytes()) {
            if name == "organization_id" {
                organization_id = Some(value.into_owned());
            }
        }
    }
    match organization_id {
        Some(organization_id) => Ok(InfoQuery { organization_id }),
        None => Err(RequestValidationError::MissingQuery {
            parameter: "organization_id",
        }),
    }
}

#[must_use]
pub fn decode_list_query(raw_query: Option<&str>) -> ListFilter {
    let mut organization_id: Option<String> = None;
    let mut organization_alias: Option<String> = None;
    if let Some(raw) = raw_query {
        for (name, value) in parse(raw.as_bytes()) {
            match name.as_ref() {
                "org_id" => organization_id = Some(value.into_owned()),
                "org_alias" => organization_alias = Some(value.into_owned()),
                _ => {}
            }
        }
    }
    ListFilter::from_query(organization_id.as_deref(), organization_alias.as_deref())
}

pub struct OrganizationRequest {
    pub organizations: Vec<String>,
}

impl OrganizationRequest {
    // OrganizationRequest's pydantic validation, in FastAPI's 422 shapes
    pub fn decode(value: &Json) -> Result<Self, RequestValidationError> {
        let fields = match value {
            Json::Object(fields) => fields,
            Json::Null => return Err(RequestValidationError::MissingBody),
            non_object @ (Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
                return Err(RequestValidationError::ModelAttributes {
                    input: non_object.clone(),
                });
            }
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
                non_text => {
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

#[derive(Serialize)]
#[serde(untagged)]
enum Location {
    Field(&'static str),
    Index(usize),
}

fn issue(
    kind: &'static str,
    loc: Vec<Location>,
    msg: &'static str,
    input: Json,
) -> ValidationIssue {
    ValidationIssue {
        kind,
        loc,
        msg,
        input,
    }
}

impl IntoResponse for RequestValidationError {
    fn into_response(self) -> Response {
        let problem = match self {
            Self::MissingQuery { parameter } => issue(
                "missing",
                vec![Location::Field("query"), Location::Field(parameter)],
                "Field required",
                Json::Null,
            ),
            Self::MissingBody => issue(
                "missing",
                vec![Location::Field("body")],
                "Field required",
                Json::Null,
            ),
            Self::InvalidJson { message } => {
                let mut context = IndexMap::new();
                context.insert("error".to_owned(), Json::Text(message));
                issue(
                    "json_invalid",
                    vec![Location::Field("body"), Location::Index(0)],
                    "JSON decode error",
                    Json::Object(context),
                )
            }
            Self::ModelAttributes { input } => issue(
                "model_attributes_type",
                vec![Location::Field("body")],
                "Input should be a valid dictionary or object to extract fields from",
                input,
            ),
            Self::MissingOrganizations { input } => issue(
                "missing",
                vec![Location::Field("body"), Location::Field("organizations")],
                "Field required",
                input,
            ),
            Self::NotList { input } => issue(
                "list_type",
                vec![Location::Field("body"), Location::Field("organizations")],
                "Input should be a valid list",
                input,
            ),
            Self::NotString { index, input } => issue(
                "string_type",
                vec![
                    Location::Field("body"),
                    Location::Field("organizations"),
                    Location::Index(index),
                ],
                "Input should be a valid string",
                input,
            ),
        };
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            AxumJson(ValidationBody {
                detail: vec![problem],
            }),
        )
            .into_response()
    }
}
