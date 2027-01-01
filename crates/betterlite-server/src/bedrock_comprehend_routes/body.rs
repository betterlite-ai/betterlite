use std::mem;
use std::sync::Arc;

use axum::Error;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{
    DecodedJson, JsonObject, MediaTypeKind, ParsedBody, RequestBodyError, RequestBodyInput,
    classify_media_type,
};

use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::error_body::json_error;
use crate::mcp::oauth_routes::body_failure;
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::passthrough_route_helpers::request_facts::create_request_copy;
use crate::request_body::{decode_request_body, read_request_body};
use crate::state::ServerState;

const NOT_AN_OBJECT: &str = "Request body must be a JSON object";

#[derive(Debug, thiserror::Error)]
pub(super) enum BodyReadError {
    #[error(transparent)]
    Json(#[from] RequestBodyError),
    #[error("the request body could not be read: {0}")]
    Unreadable(#[source] Error),
}

// B1100's body read over the bytes the auth stage already parsed, or over one read that puts the body back
pub(super) async fn request_json_body(request: &mut Request) -> Result<JsonObject, BodyReadError> {
    if let Some(input) = request
        .extensions()
        .get::<RequestBodyInput>()
        .filter(|input| input.cached_body.is_some())
    {
        return json_body_from(request, input);
    }
    let bytes = restored_body(request).await?;
    let input = body_input(request, &bytes);
    json_body_from(request, &input)
}

fn json_body_from(
    request: &Request,
    input: &RequestBodyInput,
) -> Result<JsonObject, BodyReadError> {
    let limits = ApiLimits::default();
    let content_type = input.headers.get("content-type").map_or("", String::as_str);
    // Binary auth caches {} for arrays and invalid bytes, but AWS signs only a decoded JSON object.
    if classify_media_type(content_type) == MediaTypeKind::Binary {
        let DecodedJson::Parsed { body, .. } = decode_request_body(&input.body, &limits)? else {
            return Err(BodyReadError::Json(RequestBodyError::InvalidJson));
        };
        return Ok(input.cached_body.as_ref().map_or(body, ParsedBody::visible));
    }
    let settings = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map_or_else(RequestBodySettings::default, |state| {
            state.config.sections.request_body
        });
    let result = read_request_body(input, &settings, &limits)?;
    Ok(result.body)
}

// the pass-through handler reads the body again, so the read that decides the signing inputs restores it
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
        // B3618's public copy is what builds Starlette's dict(request.headers)
        headers: create_request_copy(request).headers.into_iter().collect(),
        query_params: query_parameters(request.uri().query())
            .into_iter()
            .collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}

pub(super) fn buffer_error(error: BufferError, limit: usize) -> BodyReadError {
    match error {
        BufferError::TooLarge { observed } => {
            BodyReadError::Json(RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
                observed,
                limit,
            }))
        }
        BufferError::Unreadable(source) => BodyReadError::Unreadable(source),
    }
}

// the model path's own 400, as B3620 answers it: the body error's facts, or the unreadable text
#[must_use]
pub(super) fn bedrock_failure(error: &BodyReadError) -> Response {
    match error {
        BodyReadError::Json(source) => body_failure(source),
        BodyReadError::Unreadable(source) => json_error(
            StatusCode::BAD_REQUEST,
            &source.to_string(),
            "invalid_request_error",
            "400",
        ),
    }
}

impl BodyReadError {
    // LiteLLM's Comprehend routes raise HTTPException with a plain string detail for every failure
    pub(super) fn comprehend_detail(&self) -> String {
        match self {
            Self::Json(RequestBodyError::NotAnObject) => String::from(NOT_AN_OBJECT),
            Self::Json(source) => source.to_string(),
            Self::Unreadable(source) => source.to_string(),
        }
    }
}
