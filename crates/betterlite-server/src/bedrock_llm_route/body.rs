use std::collections::BTreeMap;
use std::mem;
use std::sync::Arc;

use axum::Error;
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{JsonObject, RequestBodyError, RequestBodyInput};

use crate::api::request_body::read_request_body;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::error_body::json_error;
use crate::mcp::oauth_routes::body_failure;
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(super) enum BodyReadError {
    #[error(transparent)]
    Json(#[from] RequestBodyError),
    #[error("the request body could not be read: {0}")]
    Unreadable(#[source] Error),
}

// B1100's body read over the body the auth stage cached, or over one read of the stream when it cached none
pub(super) async fn request_json_body(request: &mut Request) -> Result<JsonObject, BodyReadError> {
    let input = match request.extensions().get::<RequestBodyInput>().cloned() {
        Some(input) if input.cached_body.is_some() => input,
        _ => buffered_input(request).await?,
    };
    let settings = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map_or_else(RequestBodySettings::default, |state| {
            state.config.sections.request_body
        });
    Ok(read_request_body(&input, &settings, &ApiLimits::default())?.body)
}

async fn buffered_input(request: &mut Request) -> Result<RequestBodyInput, BodyReadError> {
    let limit = max_body_bytes(request);
    let stream = mem::take(request.body_mut());
    let bytes = match read_body(stream, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(BodyReadError::Json(RequestBodyError::Limit(
                ApiLimitError::JsonTooLarge { observed, limit },
            )));
        }
        Err(BufferError::Unreadable(source)) => {
            return Err(BodyReadError::Unreadable(source));
        }
    };
    Ok(RequestBodyInput {
        method: request.method().as_str().to_owned(),
        route_path: request.uri().path().to_owned(),
        headers: header_map(request.headers()),
        query_params: query_parameters(request.uri().query())
            .into_iter()
            .collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    })
}

fn header_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

pub(super) fn failure_response(error: &BodyReadError) -> Response {
    match error {
        BodyReadError::Json(failure) => body_failure(failure),
        BodyReadError::Unreadable(message) => json_error(
            StatusCode::BAD_REQUEST,
            &message.to_string(),
            "invalid_request_error",
            "400",
        ),
    }
}
