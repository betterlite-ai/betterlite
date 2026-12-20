use betterlite_config::sections::settings::JsonValue;
use betterlite_context::chat_config_selection::foundry::{AzureAiRoute, get_azure_ai_route};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use crate::stream_chunks::restamp::should_return_raw_model_name;

const ATTEMPTED_FALLBACKS: &str = "x-litellm-attempted-fallbacks";
const MODEL_GROUP: &str = "x-litellm-model-group";
const FASTEST_RESPONSE: &str = "fastest_response_batch_completion";
const ROUTER_STAMP: &str = "azure_model_router_selected_model";

// _override_openai_response_model for a dict body: the skips run in LiteLLM's order, then the model is replaced
pub(crate) fn override_model(
    body: &mut JsonMap,
    hidden: &JsonMap,
    data: &JsonMap,
    client_model: Option<&str>,
) {
    let Some(requested) = client_model.filter(|model| !model.is_empty()) else {
        return;
    };
    if should_return_raw_model_name(&decision_object(data)) {
        return;
    }
    let additional = additional_headers(hidden);
    if attempted_fallbacks(additional).is_some_and(|count| count > 0_i64) {
        return;
    }
    let Some(response_model) = requested_model(hidden, additional, requested) else {
        return;
    };
    if is_model_router(hidden, response_model) {
        return;
    }
    if !body.contains_key("model") {
        return;
    }
    body.insert(
        "model".to_owned(),
        JsonValue::String(response_model.to_owned()),
    );
}

fn additional_headers(hidden: &JsonMap) -> Option<&JsonMap> {
    match hidden.get("additional_headers") {
        Some(JsonValue::Object(headers)) => Some(headers),
        Some(_) | None => None,
    }
}

fn attempted_fallbacks(additional: Option<&JsonMap>) -> Option<i64> {
    match additional?.get(ATTEMPTED_FALLBACKS)? {
        JsonValue::Number(number) => number.as_i64(),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::String(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => None,
    }
}

// A fastest_response batch completion answers the winning group instead of the comma-separated list
fn requested_model<'model>(
    hidden: &'model JsonMap,
    additional: Option<&'model JsonMap>,
    requested: &'model str,
) -> Option<&'model str> {
    let fastest = hidden.get(FASTEST_RESPONSE).is_some_and(is_set);
    if !fastest {
        return Some(requested);
    }
    additional
        .and_then(|headers| headers.get(MODEL_GROUP))
        .and_then(JsonValue::as_str)
        .filter(|winning| !winning.is_empty())
}

// _is_azure_model_router_request: the response stamp, then the deployment path, then the client's name
fn is_model_router(hidden: &JsonMap, requested: &str) -> bool {
    if let Some(JsonValue::String(selected)) = hidden.get(ROUTER_STAMP)
        && !selected.is_empty()
    {
        return true;
    }
    let deployment = hidden
        .get("litellm_model_name")
        .filter(|value| is_set(value))
        .or_else(|| hidden.get("model").filter(|value| is_set(value)));
    [deployment.and_then(JsonValue::as_str), Some(requested)]
        .into_iter()
        .flatten()
        .any(|candidate| get_azure_ai_route(candidate) == AzureAiRoute::ModelRouter)
}

// Python truthiness for the values hidden params carry
fn is_set(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(flag) => *flag,
        JsonValue::Number(number) => number.as_f64().is_some_and(|float| float != 0.0_f64),
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(items) => !items.is_empty(),
        JsonValue::Object(fields) => !fields.is_empty(),
    }
}
