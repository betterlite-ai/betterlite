use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use serde::Serialize;

use self::handlers::handle;
use super::decode::{DecodeError, TypedValue, decode_jwt_mapping_request};
use super::error::JwtMappingFailure;
use super::service::{JwtMappingState, failure};
use super::types::RequestError;

mod handlers;

pub const CREATE_PATH: &str = "/jwt/key/mapping/new";
pub const UPDATE_PATH: &str = "/jwt/key/mapping/update";
pub const DELETE_PATH: &str = "/jwt/key/mapping/delete";
pub const LIST_PATH: &str = "/jwt/key/mapping/list";
pub const INFO_PATH: &str = "/jwt/key/mapping/info";
pub const NOT_FOUND_DETAIL: &str = "Not Found";

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<String>,
    message: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

struct Pagination {
    page: i64,
    size: i64,
}

struct IntBound {
    name: &'static str,
    default: i64,
    minimum: i64,
    maximum: Option<i64>,
}

const PAGE_BOUND: IntBound = IntBound {
    name: "page",
    default: 1,
    minimum: 1,
    maximum: None,
};

const SIZE_BOUND: IntBound = IntBound {
    name: "size",
    default: 50,
    minimum: 1,
    maximum: Some(100),
};

pub fn mount(state: JwtMappingState) -> Router {
    Router::new()
        .route(CREATE_PATH, post(handle))
        .route(UPDATE_PATH, post(handle))
        .route(DELETE_PATH, post(handle))
        .route(LIST_PATH, get(handle))
        .route(INFO_PATH, get(handle))
        .with_state(Arc::new(state))
}

fn detail(failure: JwtMappingFailure) -> Response {
    let body = DetailBody {
        detail: failure.detail,
    };
    let mut response = Json(body).into_response();
    *response.status_mut() = failure.status;
    response
}

fn validation(issues: Vec<ValidationIssue>) -> Response {
    let body = ValidationBody { detail: issues };
    let mut response = Json(body).into_response();
    *response.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
    response
}

fn field_issue(error: &RequestError) -> ValidationIssue {
    ValidationIssue {
        kind: error.kind,
        loc: error.loc.clone(),
        message: error.message.clone(),
    }
}

fn decode_body(bytes: &[u8]) -> Result<BTreeMap<String, JsonData>, Vec<ValidationIssue>> {
    match decode_jwt_mapping_request(bytes) {
        Ok(TypedValue {
            json: JsonData::Object(fields),
        }) => Ok(fields),
        Ok(TypedValue { json: _ }) => Err(vec![ValidationIssue {
            kind: "model_attributes_type",
            loc: vec!["body".to_owned()],
            message: "Input should be a valid dictionary or object to extract fields from"
                .to_owned(),
        }]),
        Err(DecodeError::Bounded(error)) => Err(vec![ValidationIssue {
            kind: "value_error",
            loc: vec!["body".to_owned()],
            message: error.to_string(),
        }]),
        Err(DecodeError::Document(error)) => Err(vec![ValidationIssue {
            kind: "json_invalid",
            loc: vec!["body".to_owned()],
            message: error.to_string(),
        }]),
        Err(DecodeError::NotAnObject) => Err(vec![ValidationIssue {
            kind: "model_attributes_type",
            loc: vec!["body".to_owned()],
            message: "Input should be a valid dictionary or object to extract fields from"
                .to_owned(),
        }]),
    }
}

fn caller_auth(context: &AuthContext) -> Result<UserAPIKeyAuth, JwtMappingFailure> {
    if let Some(caller) = context.principal.source_key.0.clone() {
        return Ok(caller);
    }
    let fields = BTreeMap::new();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).map_err(|error| {
        tracing::error!(%error, "the empty management caller could not be constructed");
        failure(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
    })
}

fn query_pairs(raw: Option<&str>) -> BTreeMap<String, String> {
    let mut pairs = BTreeMap::new();
    let Some(raw) = raw else {
        return pairs;
    };
    for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
        pairs.entry(key.into_owned()).or_insert(value.into_owned());
    }
    pairs
}

fn int_param(
    pairs: &BTreeMap<String, String>,
    bound: &IntBound,
    issues: &mut Vec<ValidationIssue>,
) -> Option<i64> {
    let Some(text) = pairs.get(bound.name) else {
        return Some(bound.default);
    };
    let Ok(value) = text.parse::<i64>() else {
        issues.push(ValidationIssue {
            kind: "int_parsing",
            loc: vec!["query".to_owned(), bound.name.to_owned()],
            message: "Input should be a valid integer, unable to parse string as an integer"
                .to_owned(),
        });
        return None;
    };
    if value < bound.minimum {
        issues.push(ValidationIssue {
            kind: "greater_than_equal",
            loc: vec!["query".to_owned(), bound.name.to_owned()],
            message: format!("Input should be greater than or equal to {}", bound.minimum),
        });
        return None;
    }
    if let Some(maximum) = bound.maximum
        && value > maximum
    {
        issues.push(ValidationIssue {
            kind: "less_than_equal",
            loc: vec!["query".to_owned(), bound.name.to_owned()],
            message: format!("Input should be less than or equal to {maximum}"),
        });
        return None;
    }
    Some(value)
}

fn pagination(pairs: &BTreeMap<String, String>) -> Result<Pagination, Vec<ValidationIssue>> {
    let mut issues = Vec::new();
    let page = int_param(pairs, &PAGE_BOUND, &mut issues);
    let size = int_param(pairs, &SIZE_BOUND, &mut issues);
    match (page, size) {
        (Some(page), Some(size)) => Ok(Pagination { page, size }),
        (Some(_), None) | (None, Some(_)) | (None, None) => Err(issues),
    }
}
