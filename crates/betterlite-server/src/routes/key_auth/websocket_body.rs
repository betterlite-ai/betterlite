use std::collections::BTreeMap;

use axum::http::Method;
use betterlite_core::api::deepgram::listen_metadata::query::decode_listen_query;
use betterlite_core::api::request_body::{ParsedBody, RequestBodyInput};
use serde::Serialize;

const DEEPGRAM_LISTEN_PATHS: [&str; 2] = ["/deepgram/v1/listen", "/deepgram/listen"];

#[derive(Clone, Serialize)]
pub(crate) struct WebSocketBody {
    pub(crate) model: String,
}

impl WebSocketBody {
    pub(super) fn from_query(
        route: String,
        query: Option<&str>,
    ) -> Option<(Self, RequestBodyInput)> {
        let socket = Self {
            model: query_model(&route, query),
        };
        let body = serde_json::to_vec(&socket).ok()?;
        let parsed = ParsedBody::from_client_body(serde_json::from_slice(&body).ok()?);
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
