use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, header};
use betterlite_models::model_registration::JsonObject;

use crate::auth::query_json;
use crate::auth::request_body_safety::request_object;
use crate::auth::route_match::decoded_route_path;

// the request facts the stages read, decoded once by their shared input builder
pub struct StageRequest {
    pub route: String,
    pub method: Option<String>,
    pub headers: HeaderMap,
    pub query: JsonObject,
    pub body: JsonObject,
}

impl StageRequest {
    pub(crate) fn read(request: &Request<Body>, body: Option<&Bytes>) -> Self {
        let path = request.uri().path();
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        Self {
            route: decoded_route_path(path).unwrap_or_else(|| path.to_owned()),
            method: Some(request.method().as_str().to_uppercase()),
            headers: request.headers().clone(),
            query: query_json(request.uri().query()),
            body: body
                .and_then(|bytes| request_object(bytes, content_type))
                .unwrap_or_default(),
        }
    }
}

mod tests;
