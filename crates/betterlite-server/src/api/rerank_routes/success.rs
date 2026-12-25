use std::collections::BTreeMap;

use axum::Json as AxumJson;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};

use super::RerankRouteState;

// The endpoint's RESPONSE HEADERS block: hidden params first, the request's call id as the fallback
pub(crate) fn answered(
    state: &RerankRouteState,
    key: &UserAPIKeyAuth,
    data: &RequestData,
    call_id: &str,
    response: RerankResponse,
) -> Response {
    let hidden = response.hidden_params.clone();
    let key_view = KeyHeaderView::from_key(key).unwrap_or_default();
    let header_call_id =
        hidden_text(&hidden, "litellm_call_id").unwrap_or_else(|| call_id.to_owned());
    let input = CustomHeadersInput {
        model_region: key_view.allowed_model_region.clone(),
        key: key_view,
        call_id: Some(header_call_id),
        model_id: hidden_text(&hidden, "model_id"),
        cache_key: hidden_text(&hidden, "cache_key"),
        api_base: hidden_text(&hidden, "api_base"),
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        response_cost: hidden
            .get("response_cost")
            .map(|value| serde_json::to_value(value).unwrap_or(JsonValue::Null)),
        hidden_params: object_of(&hidden),
        fastest_batch: None,
        request_data: object_of(data),
        timeout: None,
        logging: None,
        read_timing_from_logging: true,
        extra: additional_headers(&hidden),
    };
    let headers = custom_headers(&input, state.detailed_timing);
    (headers, AxumJson(response)).into_response()
}

// `hidden_params.get(key, None) or ""`: only a truthy string names a header value
pub(super) fn hidden_text(hidden: &BTreeMap<String, Json>, name: &str) -> Option<String> {
    match hidden.get(name) {
        Some(Json::Text(text)) if !text.is_empty() => Some(text.clone()),
        Some(
            Json::Text(_)
            | Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_),
        )
        | None => None,
    }
}

// `**additional_headers`: each entry reaches get_custom_headers as a header-value pair
fn additional_headers(hidden: &BTreeMap<String, Json>) -> Vec<(String, JsonValue)> {
    let Some(Json::Object(fields)) = hidden.get("additional_headers") else {
        return Vec::new();
    };
    fields
        .iter()
        .filter_map(|(name, value)| {
            serde_json::to_value(value)
                .ok()
                .map(|converted| (name.clone(), converted))
        })
        .collect()
}

// LiteLLM hands get_custom_headers a dict; the serde form is that dict
pub(crate) fn object_of<T>(value: &T) -> JsonMap
where
    T: serde::Serialize + ?Sized,
{
    serde_json::to_value(value)
        .ok()
        .and_then(|converted| converted.as_object().cloned())
        .unwrap_or_default()
}
