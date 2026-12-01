use std::collections::BTreeMap;

use axum::body::Body;
use axum::response::Response;
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{JsonObject as RequestBody, RequestBodyInput};
use http::request::Parts;

use crate::api::request_body::read_request_body;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::mcp::oauth_routes::body_failure;

// _read_request_body: the body read the POST handlers do themselves, decoded by B1100 the way auth would
pub(super) async fn read_json(
    parts: &Parts,
    incoming: Body,
    settings: &Settings,
    limits: &ApiLimits,
) -> Result<RequestBody, Box<Response>> {
    let limit = limits.max_json_bytes;
    let bytes = match read_body(incoming, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(_reason)) => {
            return Err(Box::new(unreadable_body_response()));
        }
    };
    let input = RequestBodyInput {
        method: parts.method.as_str().to_owned(),
        route_path: parts.uri.path().to_owned(),
        headers: headers(parts),
        query_params: BTreeMap::new(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    match read_request_body(&input, settings, limits) {
        Ok(result) => Ok(result.body),
        Err(error) => Err(Box::new(body_failure(&error))),
    }
}

// _read_request_body classifies the body by the lowercased content-type header
fn headers(parts: &Parts) -> BTreeMap<String, String> {
    parts
        .headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_ascii_lowercase(), text.to_owned()))
        })
        .collect()
}
