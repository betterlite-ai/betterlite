use std::collections::BTreeMap;

use axum::Json;
use axum::extract::Request;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use url::form_urlencoded;

use super::router::CommonRoutesDeps;
use crate::passthrough_openai_routes::helpers::{HeaderBuildError, internal_error};

pub(super) const DEFAULT_GEMINI_BASE: &str = "https://generativelanguage.googleapis.com";
pub(super) const DEFAULT_COHERE_BASE: &str = "https://api.cohere.com";
pub(super) const DEFAULT_MISTRAL_BASE: &str = "https://api.mistral.ai";
pub(super) const DEFAULT_TYPESAFE_BASE: &str = "https://api.typesafe.ai";
pub(super) const DEFAULT_OPENROUTER_BASE: &str = "https://openrouter.ai/api/v1";
pub(super) const DEFAULT_ANTHROPIC_BASE: &str = "https://api.anthropic.com";
pub(super) const DEFAULT_CURSOR_BASE: &str = "https://api.cursor.com";

pub(super) const GEMINI_MISSING_KEY: &str = "Required 'GEMINI_API_KEY'/'GOOGLE_API_KEY' in environment to make pass-through calls to Google AI Studio.";
pub(super) const CURSOR_MISSING_KEY: &str = "Cursor API key not found. Add Cursor credentials via the UI (Models + Endpoints \u{2192} LLM Credentials) or set CURSOR_API_KEY environment variable.";
pub(super) const INVALID_CREDENTIAL_HEADER: &str =
    "the pass-through credential is not a valid header value";

// a failure is an already-built response, boxed so it stays out of every Result's Err slot
pub(super) type RouteResult<T> = Result<T, Box<Response>>;

// Python's `os.getenv(name) or fallback`: an empty variable counts as unset
pub(super) fn environment_base(
    environment: &BTreeMap<String, String>,
    name: &str,
    fallback: &str,
) -> String {
    environment
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

pub(super) fn provider_target(
    deps: &CommonRoutesDeps,
    base: &str,
    endpoint: &str,
) -> RouteResult<String> {
    deps.target_url.target_url(base, endpoint).map_err(|error| {
        tracing::error!(%error, "the pass-through target URL could not be built");
        Box::new(internal_error(&error.to_string()))
    })
}

// an undeclared password is what LiteLLM formats into the header, so the text is Bearer None
pub(super) fn bearer_value(key: Option<&SecretString>) -> SecretString {
    key.map_or_else(
        || SecretString::from("Bearer None".to_owned()),
        |secret| SecretString::from(format!("Bearer {}", secret.expose_secret())),
    )
}

pub(super) fn authorization_header(value: &SecretString) -> RouteResult<HeaderMap> {
    let header = HeaderValue::from_str(value.expose_secret()).map_err(|error| {
        tracing::error!(%error, "the pass-through credential is not a valid header value");
        Box::new(internal_error(INVALID_CREDENTIAL_HEADER))
    })?;
    let mut headers = HeaderMap::with_capacity(1);
    headers.insert(AUTHORIZATION, header);
    Ok(headers)
}

pub(super) fn secret_header_map(
    headers: &IndexMap<String, SecretString>,
) -> Result<HeaderMap, HeaderBuildError> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let header_name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| HeaderBuildError::Name {
                name: name.clone(),
                source,
            })?;
        let header_value =
            HeaderValue::from_bytes(value.expose_secret().as_bytes()).map_err(|source| {
                HeaderBuildError::Value {
                    name: name.clone(),
                    source,
                }
            })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

#[must_use]
// ast-grep-ignore: no-one-line-functions - the task names is_url_streaming and the Gemini and Cohere routes call it
pub(super) fn is_url_streaming(target: &str) -> bool {
    target.contains("stream")
}

// removesuffix("/").removesuffix("/v1"), one occurrence of each at most
#[must_use]
pub(super) fn openrouter_api_root(base: &str) -> String {
    let without_slash = base.strip_suffix('/').unwrap_or(base);
    let without_v1 = without_slash.strip_suffix("/v1").unwrap_or(without_slash);
    without_v1.to_owned()
}

// b64encode(f"{key}:".encode()).decode("ascii") behind the Basic scheme
#[must_use]
pub(super) fn cursor_basic_auth(key: &SecretString) -> String {
    let credentials = SecretString::from(format!("{}:", key.expose_secret()));
    let encoded = STANDARD.encode(credentials.expose_secret());
    format!("Basic {encoded}")
}

// request.query_params.get("key") or request.headers.get("x-goog-api-key"), an empty query value falling through
pub(super) fn gemini_caller_key(request: &Request) -> Option<String> {
    let query = request.uri().query().unwrap_or_default();
    let mut from_query: Option<String> = None;
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        if name == "key" {
            from_query = Some(value.into_owned());
        }
    }
    from_query.filter(|value| !value.is_empty()).map_or_else(
        || {
            request.headers().get("x-goog-api-key").map(|value| {
                value
                    .as_bytes()
                    .iter()
                    .map(|byte| char::from(*byte))
                    .collect::<String>()
            })
        },
        Some,
    )
}

// dict(request.query_params) with the upstream key replacing any caller key
pub(super) fn gemini_query_params(
    query: Option<&str>,
    api_key: &SecretString,
) -> IndexMap<String, String> {
    let mut params = IndexMap::new();
    if let Some(query_text) = query {
        for (name, value) in form_urlencoded::parse(query_text.as_bytes()) {
            params.insert(name.into_owned(), value.into_owned());
        }
    }
    params.insert("key".to_owned(), api_key.expose_secret().to_owned());
    params
}

#[derive(Serialize)]
struct DetailBody<'body> {
    detail: &'body str,
}

// ast-grep-ignore: no-one-line-functions - HTTPException's detail body is built once for the two 401 arms
pub(super) fn detail_response(status: StatusCode, detail: &str) -> Response {
    (status, Json(DetailBody { detail })).into_response()
}
