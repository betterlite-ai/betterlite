use std::collections::BTreeMap;

use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::request_intake::IntakeCaller;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};

use super::state::ThreadRouteState;

// proxy_server.py's create_threads/get_thread/add_messages/get_messages header block.
pub(crate) fn response_headers(
    state: &ThreadRouteState,
    caller: &IntakeCaller,
    data: &BTreeMap<String, Json>,
    hidden: &JsonMap,
) -> HeaderMap {
    let key = caller
        .auth
        .as_ref()
        .and_then(|auth| auth.principal.source_key.0.as_ref())
        .and_then(|source| KeyHeaderView::from_key(source).ok())
        .unwrap_or_default();
    let model_region = key.allowed_model_region.clone();
    let input = CustomHeadersInput {
        key,
        call_id: None,
        model_id: hidden_text(hidden, "model_id"),
        cache_key: hidden_text(hidden, "cache_key"),
        api_base: hidden_text(hidden, "api_base"),
        version: Some(String::from(env!("CARGO_PKG_VERSION"))),
        model_region,
        response_cost: None,
        hidden_params: hidden.clone(),
        fastest_batch: None,
        request_data: json_map(data),
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    custom_headers(&input, state.timing)
}

// hidden_params.get(name, None) or "": a null or empty entry leaves the header out downstream
fn hidden_text(hidden: &JsonMap, name: &str) -> Option<String> {
    match hidden.get(name)? {
        JsonValue::String(text) => Some(text.clone()),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => None,
    }
}

// the decorated data dict get_custom_headers reads its call id and limits from
pub(crate) fn json_map(data: &BTreeMap<String, Json>) -> JsonMap {
    let mut fields = JsonMap::new();
    for (name, value) in data {
        if let Ok(converted) = serde_json::to_value(value) {
            fields.insert(name.clone(), converted);
        }
    }
    fields
}
