use std::mem;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{JsonObject, RequestBodyError, RequestBodyInput};
use betterlite_core::api::request_form::values::FormFields;

use super::request_facts::request_headers;
use super::streaming::content_type;
use crate::api::request_body::read_request_body;
use crate::api::request_form::{RequestFormBody, RequestFormError, get_request_body};
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::mcp::oauth_routes::wire::query_parameters;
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

// B1100's body read over the bytes the auth stage already parsed, or over one read that puts the body back
pub(super) async fn request_json_body(request: &mut Request) -> Result<JsonObject, BodyReadError> {
    let cached = request
        .extensions()
        .get::<RequestBodyInput>()
        .cloned()
        .filter(|input| input.cached_body.is_some());
    let input = match cached {
        Some(input) => input,
        None => {
            let bytes = match read_and_restore(request).await {
                Ok(bytes) => bytes,
                Err(error) => return Err(buffer_error(error, max_body_bytes(request))),
            };
            body_input(request, &bytes)
        }
    };
    let settings = body_settings(request);
    let result = read_request_body(&input, &settings, &ApiLimits::default())?;
    Ok(result.body)
}

// B1101's form read over a body that is put back for the pass-through handler that follows
pub(super) async fn read_form_body(request: &mut Request) -> Result<FormFields, BodyReadError> {
    let request_content_type = content_type(request);
    let bytes = match read_and_restore(request).await {
        Ok(bytes) => bytes,
        Err(error) => return Err(buffer_error(error, max_body_bytes(request))),
    };
    let form = get_request_body("POST", &request_content_type, &bytes, &ApiLimits::default())?;
    match form {
        RequestFormBody::Form(fields) => Ok(fields),
        RequestFormBody::Empty | RequestFormBody::Json(_) => Ok(FormFields::new()),
    }
}

// pass_through_request reads the body again, so the read that decides the streaming flag restores it
async fn read_and_restore(request: &mut Request) -> Result<Bytes, BufferError> {
    let limit = max_body_bytes(request);
    let stream = mem::take(request.body_mut());
    let bytes = read_body(stream, limit).await?;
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

fn body_settings(request: &Request) -> RequestBodySettings {
    request
        .extensions()
        .get::<Arc<ServerState>>()
        .map_or_else(RequestBodySettings::default, |state| {
            state.config.sections.request_body.clone()
        })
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
