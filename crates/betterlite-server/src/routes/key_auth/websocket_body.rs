use std::collections::BTreeMap;

use axum::http::{HeaderMap, Method, header};
use betterlite_core::api::deepgram::listen_metadata::query::decode_listen_query;
use betterlite_core::api::request_body::{ParsedBody, RequestBodyInput, parse_binary_body};
use serde::Serialize;

use super::is_form_content_type;

const DEEPGRAM_LISTEN_PATHS: [&str; 2] = ["/deepgram/v1/listen", "/deepgram/listen"];

#[derive(Clone, Serialize)]
pub(crate) struct WebSocketBody {
    pub(crate) model: String,
    #[serde(skip)]
    pub(crate) raw_available: bool,
}

impl WebSocketBody {
    pub(super) fn from_query(
        route: String,
        query: Option<&str>,
        content: &HeaderMap,
    ) -> Option<(Self, RequestBodyInput)> {
        let socket = Self {
            raw_available: raw_json_available(content)?,
            model: query_model(&route, query),
        };
        let body = serde_json::to_vec(&socket).ok()?;
        let parsed = ParsedBody::from_client_body(parse_binary_body(&body));
        let input = RequestBodyInput {
            method: Method::GET.to_string(),
            route_path: route,
            headers: BTreeMap::new(),
            query_params: BTreeMap::new(),
            body,
            client_requested_model: None,
            cached_body: Some(parsed),
            form_fields: None,
        };
        Some((socket, input))
    }
}

// Starlette can return an empty form without reading the stream, but LiteLLM still excludes it from raw JSON rewrites.
fn raw_json_available(headers: &HeaderMap) -> Option<bool> {
    let Some(value) = headers.get(header::CONTENT_TYPE) else {
        return Some(true);
    };
    let bytes = value.as_bytes();
    if is_form_content_type(bytes) {
        return None;
    }
    let media = bytes.split(|byte| *byte == b';').next().unwrap_or_default();
    Some(!is_form_content_type(media))
}

fn query_model(route: &str, query: Option<&str>) -> String {
    let search = query.unwrap_or_default();
    if DEEPGRAM_LISTEN_PATHS.contains(&route) {
        return decode_listen_query(search.as_bytes())
            .requested_model()
            .to_owned();
    }
    form_urlencoded::parse(search.as_bytes())
        .filter(|(name, _value)| name == "model")
        .last()
        .map_or_else(String::new, |(_name, value)| value.into_owned())
}
