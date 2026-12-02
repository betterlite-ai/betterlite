use std::collections::BTreeMap;
use std::mem;

use axum::extract::Request;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_body::{JsonObject, RequestBodyError, RequestBodyInput};

use super::ports::ResponsesInputTokensState;
use crate::api::request_body::read_request_body;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::passthrough_route_helpers::body::BodyReadError;

// B1100's read over the body the auth stage cached, or over the stream when it cached none
pub(super) async fn json_body(
    state: &ResponsesInputTokensState,
    request: &mut Request,
) -> Result<JsonObject, BodyReadError> {
    let cached = request
        .extensions()
        .get::<RequestBodyInput>()
        .filter(|input| input.cached_body.is_some())
        .cloned();
    let input = match cached {
        Some(input) => input,
        None => stream_input(request).await?,
    };
    Ok(read_request_body(&input, &state.request_body, &state.limits)?.body)
}

// the facts the auth stage hands forward, built from the stream it left in place
async fn stream_input(request: &mut Request) -> Result<RequestBodyInput, BodyReadError> {
    let limit = max_body_bytes(request);
    let bytes = read_body(mem::take(request.body_mut()), limit)
        .await
        .map_err(|error| read_error(error, limit))?;
    Ok(body_input(request, bytes.as_ref()))
}

fn body_input(request: &Request, bytes: &[u8]) -> RequestBodyInput {
    let mut headers = BTreeMap::new();
    for (name, value) in request.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    RequestBodyInput {
        method: request.method().as_str().to_owned(),
        route_path: request.uri().path().to_owned(),
        headers,
        query_params: query_parameters(request.uri().query())
            .into_iter()
            .collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}

fn read_error(error: BufferError, limit: usize) -> BodyReadError {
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
