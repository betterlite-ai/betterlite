use axum::http::HeaderMap;
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::helpers::RESPONSE_COST_HEADER;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::state::{DispatchAnswer, PreparedDecision};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, LoggingHeaderView};

pub(super) fn success_headers(
    timing: DetailedTiming,
    prepared: &PreparedDecision,
    data: &RequestData,
    answer: &DispatchAnswer,
    rewritten: &DispatchAnswer,
) -> HeaderMap {
    let request_data = request_map(data);
    // the deployment header reads the live logging view the router wrote during dispatch, which the hook's answer carries on
    let logging = rewritten.logging.as_ref();
    custom_headers(
        &header_input(
            prepared,
            &request_data,
            &answer.hidden_params,
            &rewritten.hidden_params,
            logging,
        ),
        timing,
    )
}

// LiteLLM reads the identity headers off the dispatch hidden params, the timing and extra headers off the post-call hook's refreshed ones, and the model name off the logging view dispatch recorded the deployment in
fn header_input(
    prepared: &PreparedDecision,
    request_data: &JsonMap,
    before: &JsonMap,
    after: &JsonMap,
    logging: Option<&LoggingHeaderView>,
) -> CustomHeadersInput {
    CustomHeadersInput {
        key: prepared.key.clone(),
        call_id: Some(prepared.call_id.clone()),
        model_id: model_id(before, request_data),
        cache_key: hidden_text(before, "cache_key"),
        api_base: hidden_text(before, "api_base"),
        version: prepared.version.clone(),
        model_region: prepared.key.allowed_model_region.clone(),
        // The provider can report a cost before the proxy has recorded one on the call.
        response_cost: before
            .get("response_cost")
            .filter(|cost| !cost.is_null())
            .or_else(|| before.get("additional_headers")?.get(RESPONSE_COST_HEADER))
            .cloned(),
        hidden_params: after.clone(),
        fastest_batch: before
            .get("fastest_response_batch_completion")
            .and_then(JsonValue::as_bool),
        request_data: request_data.clone(),
        timeout: None,
        logging: logging.cloned(),
        read_timing_from_logging: true,
        extra: additional_headers(after),
    }
}

fn hidden_text(hidden: &JsonMap, field: &str) -> Option<String> {
    hidden
        .get(field)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

// LiteLLM's _get_model_id_from_response: the hidden params' model id, then litellm_metadata.model_info.id
fn model_id(hidden: &JsonMap, data: &JsonMap) -> Option<String> {
    if let Some(model) = hidden.get("model_id").and_then(JsonValue::as_str) {
        return Some(model.to_owned());
    }
    data.get("litellm_metadata")?
        .get("model_info")?
        .get("id")?
        .as_str()
        .map(str::to_owned)
}

fn request_map(data: &RequestData) -> JsonMap {
    let Ok(JsonValue::Object(fields)) = serde_json::to_value(data) else {
        return JsonMap::new();
    };
    fields
}

fn additional_headers(hidden: &JsonMap) -> Vec<(String, JsonValue)> {
    let Some(JsonValue::Object(headers)) = hidden.get("additional_headers") else {
        return Vec::new();
    };
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}
