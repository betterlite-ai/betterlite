use super::RoutedError;
use axum::http::{HeaderMap, HeaderValue};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use std::sync::PoisonError;

use crate::api::response_tail::{header_cost, header_input, header_view};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::routes::chat::Stepped;
use crate::routes::chat::headers::is_regional_model;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const MODEL_GROUP: &str = "x-litellm-model-group";
const MODEL_NAME: &str = "x-litellm-model-name";
const API_BASE: &str = "x-litellm-model-api-base";
const METADATA_BUCKETS: [&str; 2] = ["litellm_metadata", "metadata"];

// get_custom_headers over the router's answer: its hidden params, the logging object its last attempt wrote, and the group that attempt routed to
pub(super) fn routed_headers(
    step: &Stepped,
    hidden: &JsonMap,
    call_id: &str,
) -> Result<(HeaderMap, Option<String>), RoutedError> {
    let logging = step
        .hooked
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let view = KeyHeaderView::from_key(&step.hooked.hooks.key)?;
    let data = &step.hooked.data;
    let cost = header_cost(hidden, data);
    let mut input = header_input(view, Some(call_id), hidden, data, cost);
    input.version = Some(VERSION.to_owned());
    input.logging = Some(header_view(&logging)?);
    let group = METADATA_BUCKETS.into_iter().find_map(|bucket| {
        let Json::Object(fields) = logging.litellm_params.get(bucket)? else {
            return None;
        };
        let Json::Text(group) = fields.get("model_group")? else {
            return None;
        };
        Some(group.clone())
    });
    if let Some(name) = &group {
        input
            .extra
            .push((MODEL_GROUP.to_owned(), JsonValue::from(name.as_str())));
    }
    let timing = step.server.config.sections.detailed_timing;
    let mut headers = custom_headers(&input, timing);
    let model = hidden.get("litellm_model_name").and_then(JsonValue::as_str);
    // the deployment the answering attempt called, as the SDK stamped it on the response
    if let Some(name) = model.and_then(|text| HeaderValue::try_from(text).ok()) {
        headers.insert(MODEL_NAME, name);
    }
    // a regional deployment resolves its base from the environment at call time, so B10230's empty header stays (docs/deviations/B10230.yaml)
    if model.is_some_and(is_regional_model) {
        headers
            .entry(API_BASE)
            .or_insert(HeaderValue::from_static(""));
    }
    Ok((headers, group))
}
