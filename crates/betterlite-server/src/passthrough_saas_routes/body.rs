use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{JsonObject, RequestBodyError, RequestBodyInput};

use crate::api::request_body::read_request_body;
use crate::mcp::oauth_routes::body_failure;
use crate::mcp::oauth_routes::wire::query_parameters;
use crate::passthrough_route_factory::read_request_body as read_stream_body;
use crate::sso_login_entry::response::proxy_exception;
use crate::state::ServerState;

// B1100's decode of the body the auth stage buffered; only the non-object shape has a caller-specific answer
pub(crate) enum JsonBodyError {
    NotAnObject,
    Response(Box<Response>),
}

pub(crate) async fn request_json_body(request: &mut Request) -> Result<JsonObject, JsonBodyError> {
    let bytes = request_body_bytes(request)
        .await
        .map_err(|response| JsonBodyError::Response(Box::new(response)))?;
    decode_cached_json(request, &bytes)
}

fn decode_cached_json(request: &Request, bytes: &Bytes) -> Result<JsonObject, JsonBodyError> {
    let input = cached_input(request, bytes);
    let settings = request
        .extensions()
        .get::<Arc<ServerState>>()
        .map_or_else(RequestBodySettings::default, |state| {
            state.config.sections.request_body
        });
    match read_request_body(&input, &settings, &ApiLimits::default()) {
        Ok(result) => Ok(result.body),
        Err(RequestBodyError::NotAnObject) => Err(JsonBodyError::NotAnObject),
        Err(error) => Err(JsonBodyError::Response(Box::new(body_failure(&error)))),
    }
}

// the bytes auth buffered with the body; a route reached without that stage reads the stream and puts it back
pub(crate) async fn request_body_bytes(request: &mut Request) -> Result<Bytes, Response> {
    if let Some(input) = request.extensions().get::<RequestBodyInput>() {
        return Ok(Bytes::from(input.body.clone()));
    }
    let bytes = read_stream_body(request).await.map_err(|exception| {
        tracing::error!(%exception, "the pass-through request body could not be read");
        proxy_exception(&exception)
    })?;
    *request.body_mut() = Body::from(bytes.clone());
    Ok(bytes)
}

fn cached_input(request: &Request, bytes: &Bytes) -> RequestBodyInput {
    request
        .extensions()
        .get::<RequestBodyInput>()
        .cloned()
        .unwrap_or_else(|| body_input(request, bytes))
}

fn body_input(request: &Request, bytes: &Bytes) -> RequestBodyInput {
    RequestBodyInput {
        method: request.method().as_str().to_owned(),
        route_path: request.uri().path().to_owned(),
        headers: lowercased_headers(request.headers()),
        query_params: query_parameters(request.uri().query())
            .into_iter()
            .collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}

fn lowercased_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_ascii_lowercase(), text.to_owned()))
        })
        .collect()
}
