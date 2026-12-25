use std::collections::BTreeMap;
use std::mem;

use axum::extract::Request;
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::RequestBodyInput;

use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::request_body::read_request_body;

use super::errors::Raised;
use super::hooks::JsonObject;

// B1100's read over the body the auth stage cached, or over the stream when it cached none
pub(crate) async fn read_json(
    settings: &Settings,
    request: &mut Request,
) -> Result<JsonObject, Raised> {
    let cached = request
        .extensions()
        .get::<RequestBodyInput>()
        .cloned()
        .filter(|input| input.cached_body.is_some());
    let input = match cached {
        Some(input) => input,
        None => stream_input(request).await?,
    };
    let result = read_request_body(&input, settings, &ApiLimits::default())
        .map_err(|error| Raised::internal(&error))?;
    serde_json::to_value(&result.body)
        .and_then(serde_json::from_value::<JsonObject>)
        .map_err(|error| Raised::internal(&error))
}

// The same facts the auth stage hands forward, built from the stream a handler-level mount still holds
async fn stream_input(request: &mut Request) -> Result<RequestBodyInput, Raised> {
    let limit = max_body_bytes(request);
    let stream = mem::take(request.body_mut());
    let bytes = read_body(stream, limit)
        .await
        .map_err(|error| match error {
            BufferError::TooLarge { observed } => Raised::Other {
                message: format!(
                    "the request body is {observed} bytes, over the {limit} byte limit"
                ),
                status: Some(413_u16),
            },
            BufferError::Unreadable(source) => Raised::Other {
                message: format!("the request body could not be read: {source}"),
                status: None,
            },
        })?;
    Ok(input_for(request, &bytes))
}

fn input_for(request: &Request, bytes: &[u8]) -> RequestBodyInput {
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
        query_params: BTreeMap::new(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    }
}
