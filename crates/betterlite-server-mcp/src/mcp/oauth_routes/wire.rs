use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::Json;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_route_patterns::canonical::{RequestRouteSource, get_request_route};
use betterlite_auth::trusted_network::request::{NetworkRequest, get_mcp_client_ip};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::JsonObject as BodyObject;
use betterlite_core::api::request_body::{RequestBodyError, RequestBodyInput};
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_destination::parameters::populate_request_parameters;
use betterlite_models::decisions::Json as JsonValue;
use indexmap::IndexMap;

use super::ports::{FlowBody, FlowReply, RequestParts};
use betterlite_server_base::request_body::read_request_body;

// a flow reply reaches the client as it was built, its JSON or empty redirect body under its own headers
pub(crate) fn flow_reply_response(reply: FlowReply) -> Response {
    let FlowReply {
        status,
        headers,
        body,
    } = reply;
    let mut response = match body {
        FlowBody::Json(value) => (status, Json(value)).into_response(),
        FlowBody::Token(value) => (status, Json(value)).into_response(),
        FlowBody::Redirect => (status, Body::empty()).into_response(),
    };
    for (name, value) in &headers {
        response.headers_mut().append(name.clone(), value.clone());
    }
    response
}

pub(crate) fn request_snapshot(parts: &Parts) -> RequestParts {
    RequestParts {
        method: parts.method.as_str().to_owned(),
        uri: parts.uri.clone(),
        headers: parts.headers.clone(),
        client_ip: client_ip(parts),
    }
}

fn client_ip(parts: &Parts) -> Option<String> {
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let forwarded_for = header_text(&parts.headers, "x-forwarded-for");
    let forwarded_proto = header_text(&parts.headers, "x-forwarded-proto");
    let host = header_text(&parts.headers, "host");
    let network = NetworkRequest {
        peer: peer.as_deref(),
        x_forwarded_for: forwarded_for.as_deref(),
        x_forwarded_proto: forwarded_proto.as_deref(),
        host: host.as_deref(),
        scheme: parts.uri.scheme_str().unwrap_or_default(),
    };
    get_mcp_client_ip(&network, &TrustedNetworkSettings::default())
}

// Starlette reads a header as latin-1 text, so a byte over 127 still reaches the auth builder
#[must_use]
pub fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).map(|value| {
        value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect()
    })
}

#[must_use]
pub fn query_parameters(query: Option<&str>) -> IndexMap<String, String> {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect()
}

pub(crate) fn request_route(request: &RequestParts) -> String {
    get_request_route(&RequestRouteSource {
        scope: Ok(None),
        url_path: request.uri.path(),
    })
}

pub(crate) fn read_oauth_body(
    request: &RequestParts,
    bytes: &[u8],
) -> Result<BodyObject, RequestBodyError> {
    let input = RequestBodyInput {
        method: request.method.clone(),
        route_path: request.uri.path().to_owned(),
        headers: lowercased_headers(&request.headers),
        query_params: query_parameters(request.uri.query()).into_iter().collect(),
        body: bytes.to_vec(),
        client_requested_model: None,
        cached_body: None,
        form_fields: None,
    };
    read_request_body(
        &input,
        &RequestBodySettings::default(),
        &ApiLimits::default(),
    )
    .map(|result| result.body)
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

pub(crate) fn populated_request_data(
    body: BodyObject,
    request: &RequestParts,
    server_id: &str,
) -> Result<RequestData, serde_json::Error> {
    let mut data = RequestData::new();
    for (key, value) in body {
        let converted: JsonValue = serde_json::from_value(value)?;
        data.insert(key, converted);
    }
    let query = query_parameters(request.uri.query());
    Ok(populate_request_parameters(
        &data,
        &path_parameters(server_id),
        &query,
        &request_route(request),
    ))
}

fn path_parameters(server_id: &str) -> RequestData {
    let mut parameters = RequestData::new();
    parameters.insert(
        "server_id".to_owned(),
        JsonValue::Text(server_id.to_owned()),
    );
    parameters
}
