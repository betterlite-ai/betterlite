use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException as EnvelopeException;
use betterlite_http::passthrough::get_response_headers;
use indexmap::IndexMap;
use serde::Serialize;

use super::CatalogSource;
use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::api::request_form::RequestFormError;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::json_error;
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::management_effects::wrapper::default_management_auth;
use crate::mcp::oauth_routes::body_failure;
use crate::mcp::oauth_routes::wire::header_text;
use crate::pass_through_lifecycle::handler::ports::SseByteStream;
use crate::passthrough_route_helpers::body::BodyReadError;
use crate::saml_entrypoints::error::internal_error;
use crate::sso_login_entry::response as sso_response;
use crate::sso_login_entry::response::detail;

// ast-grep-ignore: no-one-line-functions - Starlette's request.headers.get("content-type", "") asked by three readers
pub(super) fn content_type(request: &Request) -> String {
    header_text(request.headers(), header::CONTENT_TYPE.as_str()).unwrap_or_default()
}

// Starlette's dict(request.headers): one lowercased name per pair, the first value of a repeated header
pub(super) fn header_pairs(headers: &HeaderMap) -> IndexMap<String, String> {
    let mut copied = IndexMap::new();
    for name in headers.keys() {
        if let Some(text) = header_text(headers, name.as_str()) {
            copied.insert(name.as_str().to_owned(), text);
        }
    }
    copied
}

// is_json_content_type: the bare media type decides, so parameters and case do not
pub(super) fn is_json_content_type(content: &str) -> bool {
    content
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("application/json")
}

pub(super) fn catalog_view(catalog: Option<&Arc<CatalogSource>>) -> Option<&dyn ModelNameCatalog> {
    let source = catalog?;
    let names: &CatalogSource = source.as_ref();
    let narrowed: &dyn ModelNameCatalog = names;
    Some(narrowed)
}

pub(super) fn auth_key(request: &Request) -> Result<UserAPIKeyAuth, RouteFailure> {
    let source = request
        .extensions()
        .get::<AuthContext>()
        .and_then(|context| context.principal.source_key.0.as_ref());
    default_management_auth(source).map_err(|error| {
        tracing::error!(%error, "the pass-through caller key could not be rebuilt");
        RouteFailure::Internal
    })
}

// a status stream keeps the router reply's own status and B3600's filtered headers, and the bytes relay unchanged
pub(super) fn status_stream(
    status: u16,
    headers: &[(String, String)],
    stream: SseByteStream,
) -> Response {
    let upstream: HeaderMap = headers
        .iter()
        .filter_map(|(raw_name, raw_value)| {
            let name = HeaderName::try_from(raw_name.as_str()).ok()?;
            let value = HeaderValue::try_from(raw_value.as_str()).ok()?;
            Some((name, value))
        })
        .collect();
    let response_headers = get_response_headers(&upstream, None, None);
    let response_status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = response_status;
    *response.headers_mut() = response_headers;
    response
}

// the small failure a route helper hands back, rendered where the handler would answer the exception
#[derive(Debug, thiserror::Error)]
pub(super) enum RouteFailure {
    #[error("the request failed before the upstream call")]
    Internal,
    #[error("{message}")]
    Detail { status: StatusCode, message: String },
}

impl IntoResponse for RouteFailure {
    fn into_response(self) -> Response {
        match self {
            Self::Internal => internal_error(),
            Self::Detail { status, message } => error_detail(status, &message),
        }
    }
}

#[derive(Serialize)]
struct ErrorMessage {
    error: String,
}

#[derive(Serialize)]
struct DetailBody {
    detail: ErrorMessage,
}

// HTTPException(status_code=status, detail={"error": message}), the shape the gigachat and watsonx routes answer
pub(super) fn error_detail(status: StatusCode, message: &str) -> Response {
    let mut response = Json(DetailBody {
        detail: ErrorMessage {
            error: message.to_owned(),
        },
    })
    .into_response();
    *response.status_mut() = status;
    response
}

// openai_exception_handler: the exception's envelope with the headers it carries, as the configured pass-through answers
pub(super) fn exception_response(exception: &ProxyException) -> Response {
    let envelope = EnvelopeException {
        message: exception.message.clone(),
        error_type: exception.error_type.clone(),
        param: exception.param.clone(),
        code: exception.code.clone(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    let mut response = sso_response::proxy_exception(&envelope);
    for (name, value) in &exception.headers {
        if let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            response.headers_mut().append(header_name, header_value);
        }
    }
    response
}

pub(super) fn body_read_failure(error: BodyReadError) -> Response {
    match error {
        BodyReadError::Json(source)
        | BodyReadError::Form(RequestFormError::RequestBody(source)) => body_failure(&source),
        BodyReadError::Form(source) => detail(
            StatusCode::BAD_REQUEST,
            &format!("Invalid form payload: {source}"),
        ),
        BodyReadError::Unreadable(message) => json_error(
            StatusCode::BAD_REQUEST,
            &message,
            "invalid_request_error",
            "400",
        ),
    }
}
