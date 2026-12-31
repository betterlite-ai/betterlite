use crate::auth::auth_identity::AuthContext;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::pre_call::rewrites::resolve_call_id;
use axum::http::{HeaderMap, HeaderValue, header};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::openai_base_config::Object as JsonMap;
pub(super) fn request_call_id(headers: &HeaderMap) -> String {
    resolve_call_id(
        headers
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
    )
}
pub(super) fn key_view(caller: Option<&AuthContext>) -> KeyHeaderView {
    caller
        .and_then(|context| context.principal.source_key.0.as_ref())
        .and_then(|key| KeyHeaderView::from_key(key).ok())
        .unwrap_or_default()
}
pub(super) fn fill_user(data: &mut JsonObject, caller: Option<&AuthContext>) {
    if !matches!(data.get("user"), None | Some(Json::Null)) {
        return;
    }
    let user_id = caller
        .and_then(|context| context.principal.user.as_ref())
        .map(|user| user.id.as_str());
    if let Some(key_user) = user_id {
        data.insert(String::from("user"), Json::Text(key_user.to_owned()));
    }
}
pub(super) struct ServedTarget<'served> {
    pub(super) hidden: JsonMap,
    pub(super) call_id: &'served str,
    pub(super) model_id: &'served str,
    pub(super) api_base: &'served str,
    pub(super) cache_key: Option<&'served str>,
}
pub(super) fn success_headers(
    timing: DetailedTiming,
    key: KeyHeaderView,
    target: ServedTarget<'_>,
    data: &JsonObject,
    mut extra: Vec<(String, JsonValue)>,
) -> HeaderMap {
    let model_region = key.allowed_model_region.clone();
    let mut hidden_params = target.hidden;
    if let Some(JsonValue::Object(headers)) = hidden_params.remove("additional_headers") {
        extra.extend(headers.into_iter().filter(|(name, _)| {
            name.starts_with("x-litellm-attempted-") || name == "x-litellm-max-retries"
        }));
    }
    hidden_params.insert(
        String::from("litellm_call_id"),
        JsonValue::String(target.call_id.to_owned()),
    );
    let request_data = serde_json::to_value(Json::Object(data.clone()))
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    custom_headers(
        &CustomHeadersInput {
            key,
            call_id: Some(target.call_id.to_owned()),
            model_id: Some(target.model_id.to_owned()),
            cache_key: target.cache_key.map(str::to_owned),
            api_base: Some(target.api_base.to_owned()),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            model_region,
            response_cost: cost(&hidden_params, &extra),
            hidden_params,
            fastest_batch: None,
            request_data,
            timeout: None,
            logging: None,
            read_timing_from_logging: true,
            extra,
        },
        timing,
    )
}
fn cost(hidden_params: &JsonMap, extra: &[(String, JsonValue)]) -> Option<JsonValue> {
    hidden_params
        .get("response_cost")
        .filter(|value| value.is_number())
        .cloned()
        .or_else(|| {
            extra.iter().find_map(|(name, value)| {
                (name == RESPONSE_COST_HEADER && value.is_number()).then(|| value.clone())
            })
        })
}

pub(super) fn ensure_content_type(headers: &mut HeaderMap, media_type: &str) {
    if headers.contains_key(header::CONTENT_TYPE) {
        return;
    }
    let Ok(value) = HeaderValue::from_str(media_type) else {
        return;
    };
    headers.insert(header::CONTENT_TYPE, value);
}
