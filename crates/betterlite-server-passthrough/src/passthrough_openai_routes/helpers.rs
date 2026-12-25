use std::collections::BTreeMap;

use axum::Json;
use axum::extract::Request;
use axum::http::header::{InvalidHeaderName, InvalidHeaderValue};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use indexmap::IndexMap;
use serde::Serialize;

pub(crate) const ALLOWLISTS_UNREAD: &str = "The model allowlists of the key could not be read";
pub(crate) const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/";
pub(crate) const INVALID_BASE_URL: &str = "the pass-through base URL is not a valid URL";
pub(crate) const MISSING_AUTHENTICATION: &str = "the request was not authenticated";
pub(crate) const MISSING_OPENAI_KEY: &str =
    "Required 'OPENAI_API_KEY' in environment to make pass-through calls to OpenAI.";

#[derive(Serialize)]
struct ErrorBody<'body> {
    error: ErrorDetail<'body>,
}

#[derive(Serialize)]
struct ErrorDetail<'body> {
    message: &'body str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

pub(crate) fn internal_error(message: &str) -> Response {
    let body = ErrorBody {
        error: ErrorDetail {
            message,
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

pub(crate) fn openai_base_target_url(environment: &BTreeMap<String, String>) -> String {
    environment
        .get("OPENAI_API_BASE")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned())
}

pub(crate) fn endpoint_path(endpoint: &str) -> String {
    let path = endpoint.split(['?', '#']).next().unwrap_or(endpoint);
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HeaderBuildError {
    #[error("the header name {name} is not valid")]
    Name {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the value of header {name} is not valid")]
    Value {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
}

pub(crate) fn header_map(pairs: &IndexMap<String, String>) -> Result<HeaderMap, HeaderBuildError> {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        let header_name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| HeaderBuildError::Name {
                name: name.clone(),
                source,
            })?;
        let header_value = HeaderValue::from_bytes(value.as_bytes()).map_err(|source| {
            HeaderBuildError::Value {
                name: name.clone(),
                source,
            }
        })?;
        headers.insert(header_name, header_value);
    }
    Ok(headers)
}

pub fn is_websocket_upgrade(request: &Request) -> bool {
    header_has_token(request, "connection", "upgrade")
        && header_matches(request, "upgrade", "websocket")
}

fn header_has_token(request: &Request, name: &str, expected: &str) -> bool {
    request.headers().get_all(name).iter().any(|value| {
        value.to_str().is_ok_and(|tokens| {
            tokens
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case(expected))
        })
    })
}

fn header_matches(request: &Request, name: &str, expected: &str) -> bool {
    request.headers().get(name).is_some_and(|value| {
        value
            .to_str()
            .is_ok_and(|text| text.trim().eq_ignore_ascii_case(expected))
    })
}
