use std::collections::BTreeMap;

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

pub(super) fn request_facts(caller: &IntakeCaller, data: &RequestData) -> RequestFacts {
    let mut headers = IndexMap::new();
    for (name, value) in caller_headers(&caller.headers) {
        headers.insert(name, value);
    }
    let safe_headers = safe_request_headers(caller, data, &headers);
    RequestFacts {
        method: METHOD.to_owned(),
        url: request_url(caller),
        route: caller.uri.path().to_owned(),
        query: query_pairs(&caller.uri),
        query_unavailable: false,
        headers,
        safe_headers: Some(safe_headers),
        client_host: caller.client_host.clone(),
        // intake keeps the arrival time on the result for the record; no state stamp exists on this edge
        received_at: None,
        parent_span: None,
    }
}

pub(crate) fn safe_request_headers(
    caller: &IntakeCaller,
    data: &RequestData,
    headers: &IndexMap<String, String>,
) -> IndexMap<String, String> {
    let Some(server) = &caller.server else {
        return headers.clone();
    };
    let raw: BTreeMap<String, String> = headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let upstream_credential_names: Vec<String> = data
        .get("extra_headers")
        .and_then(|value| match value {
            Json::Object(values) => Some(values.keys().cloned().collect()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        })
        .unwrap_or_default();
    let request_headers = &server.config.sections.request_headers;
    let mut identity_header_names: Vec<String> = request_headers
        .user_header_mappings
        .iter()
        .map(|mapping| mapping.header_name.clone())
        .collect();
    if let Some(name) = &request_headers.user_header_name {
        identity_header_names.push(name.clone());
    }
    let auth_header = if headers.contains_key("x-litellm-api-key") {
        "x-litellm-api-key"
    } else if headers.contains_key("authorization") {
        "authorization"
    } else {
        "x-api-key"
    };
    let header_context = crate::mcp::catalog_guard::headers::HeaderSanitizeContext {
        upstream_credential_names: &upstream_credential_names,
        identity_header_names: &identity_header_names,
        custom_key_header_name: server
            .config
            .sections
            .request_intake
            .litellm_key_header_name
            .as_deref(),
        client_side_auth_header_name: auth_header,
    };
    crate::mcp::catalog_guard::headers::logging_safe_mcp_headers(&raw, &header_context)
        .into_iter()
        .collect()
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

fn query_pairs(uri: &Uri) -> Vec<(String, String)> {
    uri.query()
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect()
        })
        .unwrap_or_default()
}
