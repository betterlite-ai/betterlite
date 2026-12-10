use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, header};
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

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
        let route = decoded_route_path(path).unwrap_or_else(|| path.to_owned());
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let request_data = auth_body(request.uri().query(), body, content_type, &route);
        Self {
            route,
            method: Some(request.method().as_str().to_uppercase()),
            headers: request.headers().clone(),
            query: query_json(request.uri().query()),
            body: request_data,
        }
    }
}

// betterlite-core's populate_request_with_path_params: body values win over query and path
fn auth_body(
    query: Option<&str>,
    body: Option<&Bytes>,
    content_type: &str,
    route: &str,
) -> JsonObject {
    let parsed = match body {
        Some(bytes) if !bytes.is_empty() => request_object(bytes, content_type),
        Some(_) | None => Some(JsonObject::new()),
    };
    let Some(request_data) = parsed else {
        return JsonObject::new();
    };
    let mut query_params: IndexMap<String, String> = IndexMap::new();
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        query_params
            .entry(name.into_owned())
            .or_insert(value.into_owned());
    }
    populate_request_parameters(&request_data, &RequestData::new(), &query_params, route)
}

mod tests;
