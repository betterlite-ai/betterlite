use std::mem;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{JsonObject, RequestBodyError, RequestBodyInput};
use betterlite_core::api::request_form::values::FormFields;

use super::request_facts::request_headers;
use super::streaming::content_type;
use crate::api::request_body::read_request_body;
use crate::api::request_form::{RequestFormBody, RequestFormError, get_request_body};
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::error_body::json_error;
use crate::mcp::oauth_routes::body_failure;
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::sso_login_entry::response::detail;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub enum BodyReadError {
    #[error(transparent)]
    Json(#[from] RequestBodyError),
    #[error(transparent)]
    Form(#[from] RequestFormError),
    #[error("the request body could not be read: {0}")]
    Unreadable(String),
}

// LiteLLM's error bodies for a body read that is_streaming_request_fn raised
pub(crate) fn read_failure(error: &BodyReadError) -> Response {
    match error {
        BodyReadError::Json(source) => body_failure(source),
        BodyReadError::Form(source) => detail(
            StatusCode::BAD_REQUEST,
            &format!("Invalid form payload: {source}"),
        ),
        BodyReadError::Unreadable(message) => json_error(
            StatusCode::BAD_REQUEST,
            message,
            "invalid_request_error",
            "400",
        ),
    }
}

// B1100's body read over the bytes the auth stage already parsed, or over one read that puts the body back
pub(super) async fn request_json_body(request: &mut Request) -> Result<JsonObject, BodyReadError> {
    let cached = request
        .extensions()
        .get::<RequestBodyInput>()
        .cloned()
        .filter(|input| input.cached_body.is_some());
    let Some(input) = cached else {
        let bytes = restored_body(request).await?;
        let input = body_input(request, &bytes);
        return json_body_from(request, &input);
    };
    json_body_from(request, &input)
}

fn json_body_from(
    request: &Request,
    input: &RequestBodyInput,
) -> Result<JsonObject, BodyReadError> {
    let settings = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map_or_else(RequestBodySettings::default, |state| {
            state.config.sections.request_body
        });
    let result = read_request_body(input, &settings, &ApiLimits::default())?;
    Ok(result.body)
}

// B1101's form read over a body that is put back for the pass-through handler that follows
pub(super) async fn read_form_body(request: &mut Request) -> Result<FormFields, BodyReadError> {
    let bytes = restored_body(request).await?;
    let content = content_type(request);
    form_body_fields(&content, &bytes)
}

fn form_body_fields(content: &str, bytes: &[u8]) -> Result<FormFields, BodyReadError> {
    let form = get_request_body("POST", content, bytes, &ApiLimits::default())?;
    match form {
        RequestFormBody::Form(fields) => Ok(fields),
        RequestFormBody::Empty | RequestFormBody::Json(_) => Ok(FormFields::new()),
    }
}

// pass_through_request reads the body again, so the read that decides the streaming flag restores it
async fn restored_body(request: &mut Request) -> Result<Bytes, BodyReadError> {
    let limit = max_body_bytes(request);
    let stream = mem::take(request.body_mut());
    let bytes = read_body(stream, limit)
        .await
        .map_err(|error| buffer_error(error, limit))?;
    *request.body_mut() = Body::from(bytes.clone());
    Ok(bytes)
}

fn body_input(request: &Request, bytes: &[u8]) -> RequestBodyInput {
    RequestBodyInput {
        method: request.method().as_str().to_owned(),
        route_path: request.uri().path().to_owned(),
        headers: request_headers(request.headers()).into_iter().collect(),
        query_params: query_parameters(request.uri().query())
            .into_iter()
            .collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}

fn buffer_error(error: BufferError, limit: usize) -> BodyReadError {
    match error {
        BufferError::TooLarge { observed } => {
            BodyReadError::Json(RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
                observed,
                limit,
            }))
        }
        BufferError::Unreadable(source) => BodyReadError::Unreadable(source.to_string()),
    }
}
