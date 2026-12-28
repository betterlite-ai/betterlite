use crate::virtual_key_auth::PopulatedRequest;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, header};
use betterlite_core::api::request_body::{MediaTypeKind, classify_media_type};
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_mcp::mcp::oauth_routes::wire::query_parameters;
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
        let mut route = decoded_route_path(path).unwrap_or_else(|| path.to_owned());
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let request_data = if let Some(populated) = request.extensions().get::<PopulatedRequest>() {
            route.clone_from(&populated.route);
            populated.parsed.body.clone()
        } else {
            auth_body(request.uri().query(), body, content_type, &route)
        };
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
    if let Some(mut fields) = oauth_fields(route, query, &request_data) {
        if classify_media_type(content_type) == MediaTypeKind::Form
            && let Some(Json::Text(raw)) = request_data.get("metadata")
            && let Ok(metadata) = serde_json::from_str(raw)
        {
            fields.insert("metadata".to_owned(), metadata);
        }
        return fields;
    }
    let mut query_params: IndexMap<String, String> = IndexMap::new();
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        query_params
            .entry(name.into_owned())
            .or_insert(value.into_owned());
    }
    populate_request_parameters(&request_data, &RequestData::new(), &query_params, route)
}

pub(crate) fn oauth_fields(
    route: &str,
    query: Option<&str>,
    body: &JsonObject,
) -> Option<JsonObject> {
    let mut path = RequestData::new();
    if route != "/introspect" {
        let id = route
            .strip_prefix("/v1/mcp/server/oauth/")?
            .strip_suffix("/register")?;
        path.insert("server_id".to_owned(), Json::Text(id.to_owned()));
    }
    let params = query_parameters(query);
    Some(populate_request_parameters(body, &path, &params, route))
}

mod tests;
