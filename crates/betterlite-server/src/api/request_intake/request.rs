use std::collections::BTreeSet;

use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::input::RequestFacts;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use url::form_urlencoded;

use super::{IntakeCaller, IntakeFailure, METHOD};

pub(super) fn decode_body(body: &[u8]) -> Result<RequestData, IntakeFailure> {
    // LiteLLM's body reader treats an empty body as {}
    if body.is_empty() {
        return Ok(RequestData::new());
    }
    serde_json::from_slice::<RequestData>(body).map_err(|error| {
        IntakeFailure::error(StatusCode::BAD_REQUEST, "invalid_request_error", &error)
    })
}

pub(crate) fn request_facts(caller: &IntakeCaller, data: &RequestData) -> RequestFacts {
    let mut headers = IndexMap::new();
    for (name, value) in caller_headers(&caller.headers) {
        headers.insert(name, value);
    }
    let excluded_header_names = mcp_credential_header_names(caller, data, &headers);
    RequestFacts {
        method: METHOD.to_owned(),
        url: request_url(caller),
        route: caller.uri.path().to_owned(),
        query: query_pairs(&caller.uri),
        query_unavailable: false,
        headers,
        excluded_header_names,
        client_host: caller.client_host.clone(),
        // intake keeps the arrival time on the result for the record; no state stamp exists on this edge
        received_at: None,
        parent_span: None,
    }
}

pub(crate) fn mcp_credential_header_names(
    caller: &IntakeCaller,
    data: &RequestData,
    headers: &IndexMap<String, String>,
) -> Vec<String> {
    if caller.server.is_none() {
        return Vec::new();
    }
    let excluded_upstream_names = configured_upstream_names(data, caller);
    let client_auth_name = caller.server.as_ref().map(|server| {
        server
            .config
            .sections
            .mcp_client_side_auth
            .header_name
            .to_lowercase()
    });
    headers
        .keys()
        .map(|name| name.to_lowercase())
        .filter(|name| {
            let is_client_auth = client_auth_name.as_deref() == Some(name.as_str());
            is_client_auth || should_exclude_mcp_credential(name, &excluded_upstream_names)
        })
        .collect()
}

fn configured_upstream_names(data: &RequestData, caller: &IntakeCaller) -> BTreeSet<String> {
    let identity_names = identity_header_names(caller);
    let identity_header = caller
        .server
        .as_ref()
        .and_then(|server| {
            server
                .config
                .sections
                .request_headers
                .user_header_name
                .as_ref()
        })
        .map(|name| name.to_lowercase());
    upstream_header_names(data)
        .into_iter()
        .map(|name| name.to_lowercase())
        .filter(|name| {
            name != "authorization"
                && !identity_names.contains(name)
                && identity_header.as_deref() != Some(name.as_str())
        })
        .collect()
}

fn upstream_header_names(data: &RequestData) -> Vec<String> {
    match data.get("extra_headers") {
        Some(Json::Object(values)) => values.keys().cloned().collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => Vec::new(),
    }
}

fn identity_header_names(caller: &IntakeCaller) -> BTreeSet<String> {
    caller
        .server
        .as_ref()
        .into_iter()
        .flat_map(|server| &server.config.sections.request_headers.user_header_mappings)
        .map(|mapping| mapping.header_name.to_lowercase())
        .collect()
}

fn should_exclude_mcp_credential(name: &str, upstream_names: &BTreeSet<String>) -> bool {
    let is_mcp_credential =
        name.starts_with("x-mcp-") && name != "x-mcp-servers" && name != "x-mcp-access-groups";
    upstream_names.contains(name) || is_mcp_credential
}

fn caller_headers(headers: &HeaderMap) -> impl Iterator<Item = (String, String)> + '_ {
    // Starlette decodes headers with lowercase names, which is what the callable tests for
    headers.iter().filter_map(|(name, value)| {
        Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
    })
}

fn request_url(caller: &IntakeCaller) -> String {
    let host = caller.host.as_deref().unwrap_or("localhost");
    let path = caller
        .uri
        .path_and_query()
        .map_or_else(|| caller.uri.path().to_owned(), ToString::to_string);
    format!("http://{host}{path}")
}

// Starlette's QueryParams: '+' and percent escapes decode, and a repeated name keeps its last value.
pub(crate) fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    uri.query()
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect()
        })
        .unwrap_or_default()
}
