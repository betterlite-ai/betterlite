mod budget;
pub(crate) mod responses;
pub(crate) mod stream;
mod tests;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{header, request::Parts};
use axum::response::Response;
use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::cursor_responses_compat::{
    CursorResponsesCompatInput, Dialect, ServedModelLookup,
};
use betterlite_core::api::request_body::{DecodedJson, ParsedBody};
use betterlite_core::api::response_id_traversal::response_id::transcode;

use crate::api::responses_read_routes::error::internal;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::mcp::oauth_routes::body_failure;
use crate::request_body::decode_request_body;
use crate::state::ServerState;

pub(crate) const CHAT_PATH: &str = "/cursor/chat/completions";

async fn buffer(request: Request) -> Result<(Parts, Bytes), Box<Response>> {
    let limit = max_body_bytes(&request);
    let (parts, stream) = request.into_parts();
    let bytes = read_body(stream, limit).await.map_err(|error| {
        Box::new(match error {
            BufferError::TooLarge { observed } => body_too_large_response(observed, limit),
            BufferError::Unreadable(_) => unreadable_body_response(),
        })
    })?;
    Ok((parts, bytes))
}

// The auth service and chat intake each read bytes, so both views must carry the resolved model.
pub(crate) async fn before_auth(request: Request) -> Result<Request, Box<Response>> {
    let view = request
        .extensions()
        .get::<Arc<ServerState>>()
        .and_then(|state| state.shared.router_views.current());
    let Some(router) = view else {
        return Ok(request);
    };
    let (mut parts, bytes) = buffer(request).await?;
    let Ok(DecodedJson::Parsed { body, .. }) = decode_request_body(&bytes, &ApiLimits::default())
    else {
        return Ok(Request::from_parts(parts, Body::from(bytes)));
    };
    let mut input: CursorResponsesCompatInput =
        transcode(&body).map_err(|error| Box::new(internal(&error.to_string())))?;
    let lookup: &dyn ServedModelLookup = &router;
    if !input.resolve(Some(lookup)) {
        return Ok(Request::from_parts(parts, Body::from(bytes)));
    }
    let resolved = transcode(&input).map_err(|error| Box::new(internal(&error.to_string())))?;
    parts
        .extensions
        .insert(ParsedBody::from_client_body(resolved));
    let payload =
        serde_json::to_vec(&input).map_err(|error| Box::new(internal(&error.to_string())))?;
    parts.headers.remove(header::CONTENT_LENGTH);
    Ok(Request::from_parts(parts, Body::from(payload)))
}

pub(crate) async fn prepare(
    request: Request,
    state: &ServerState,
) -> Result<(Dialect, Request), Box<Response>> {
    let (mut parts, bytes) = buffer(request).await?;
    let decoded = decode_request_body(&bytes, &ApiLimits::default())
        .map_err(|error| Box::new(body_failure(&error)))?;
    let DecodedJson::Parsed { body, .. } = decoded else {
        return Err(Box::new(unreadable_body_response()));
    };
    let mut input: CursorResponsesCompatInput =
        transcode(&body).map_err(|error| Box::new(internal(&error.to_string())))?;
    budget::admit(state, &parts, &bytes, &mut input).await?;
    let dialect = input.dialect();
    let result = input.normalize(dialect);
    if result.dialect == Dialect::Chat {
        let cached =
            transcode(&result.body).map_err(|error| Box::new(internal(&error.to_string())))?;
        parts
            .extensions
            .insert(ParsedBody::from_client_body(cached));
    }
    let payload =
        serde_json::to_vec(&result.body).map_err(|error| Box::new(internal(&error.to_string())))?;
    parts.headers.remove(header::CONTENT_LENGTH);
    Ok((
        result.dialect,
        Request::from_parts(parts, Body::from(payload)),
    ))
}
pub(crate) mod keepalive;
