use super::request::InteractionCreateRequest;
use betterlite_http::interactions::base::Params;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;
use std::collections::BTreeMap;
use std::time::Duration;
pub(crate) const ASYNC_FLAG: &str = "acreate_interaction";
pub(crate) const DEFAULT_PROVIDER: &str = "gemini";
pub(crate) fn json_to_value(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::Text(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(json_to_value).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), json_to_value(field)))
                .collect(),
        ),
    }
}
pub(crate) fn kwargs_pairs(
    source: &IndexMap<String, Json>,
) -> impl Iterator<Item = (String, JsonValue)> {
    source
        .iter()
        .map(|(name, value)| (name.clone(), json_to_value(value)))
}
pub(crate) fn params_value(params: &Params) -> JsonValue {
    JsonValue::Object(
        params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    )
}
pub(crate) fn extra_headers_value(headers: &BTreeMap<String, String>) -> JsonValue {
    JsonValue::Object(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), JsonValue::Text(value.clone())))
            .collect(),
    )
}
pub(crate) fn timeout_value(timeout: Option<Duration>) -> JsonValue {
    timeout
        .and_then(|duration| Number::from_f64(duration.as_secs_f64()))
        .map_or(JsonValue::Null, JsonValue::Number)
}
pub(crate) fn input_json(
    input: Option<&InteractionInput>,
) -> Result<Option<JsonValue>, serde_json::Error> {
    let converted: Option<Result<JsonValue, serde_json::Error>> = input.map(|value| {
        let encoded = serde_json::to_string(value)?;
        serde_json::from_str::<JsonValue>(&encoded)
    });
    converted.transpose()
}
fn optional_text(value: Option<&str>) -> JsonValue {
    match value {
        Some(text) => JsonValue::Text(String::from(text)),
        None => JsonValue::Null,
    }
}
fn request_params(request: &InteractionCreateRequest<'_>, input: Option<&JsonValue>) -> Params {
    let model = optional_text(request.model);
    let agent = optional_text(request.agent);
    let input_value = input.cloned().unwrap_or(JsonValue::Null);
    let tools = request.tools.cloned().unwrap_or(JsonValue::Null);
    let system_instruction = optional_text(request.system_instruction);
    let generation_config = request
        .generation_config
        .cloned()
        .unwrap_or(JsonValue::Null);
    let stream = request.stream.map_or(JsonValue::Null, JsonValue::Bool);
    let store = request.store.map_or(JsonValue::Null, JsonValue::Bool);
    let background = request.background.map_or(JsonValue::Null, JsonValue::Bool);
    let environment = request.environment.cloned().unwrap_or(JsonValue::Null);
    let response_modalities = request
        .response_modalities
        .cloned()
        .unwrap_or(JsonValue::Null);
    let response_format = request.response_format.cloned().unwrap_or(JsonValue::Null);
    let response_mime_type = optional_text(request.response_mime_type);
    let previous = optional_text(request.previous_interaction_id);
    Params::from([
        (String::from("model"), model),
        (String::from("agent"), agent),
        (String::from("input"), input_value),
        (String::from("tools"), tools),
        (String::from("system_instruction"), system_instruction),
        (String::from("generation_config"), generation_config),
        (String::from("stream"), stream),
        (String::from("store"), store),
        (String::from("background"), background),
        (String::from("environment"), environment),
        (String::from("response_modalities"), response_modalities),
        (String::from("response_format"), response_format),
        (String::from("response_mime_type"), response_mime_type),
        (String::from("previous_interaction_id"), previous),
    ])
}
fn transport_params(request: &InteractionCreateRequest<'_>) -> Params {
    let mut params = Params::new();
    params.insert(
        String::from("extra_headers"),
        extra_headers_value(&request.extra_headers),
    );
    params.insert(
        String::from("extra_body"),
        request.extra_body.map_or(JsonValue::Null, params_value),
    );
    params.insert(String::from("timeout"), timeout_value(request.timeout));
    params.insert(
        String::from("custom_llm_provider"),
        optional_text(request.custom_llm_provider),
    );
    params
}
pub(crate) fn completion_kwargs(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    input: Option<&JsonValue>,
) -> Params {
    let mut params = request_params(request, input);
    params.extend(transport_params(request));
    params.insert(
        "kwargs".to_owned(),
        JsonValue::Object(kwargs_pairs(stripped_kwargs).collect()),
    );
    params
}
pub(crate) fn overlay_kwargs(params: &mut Params, stripped_kwargs: &IndexMap<String, Json>) {
    for (name, value) in stripped_kwargs {
        params.insert(name.clone(), json_to_value(value));
    }
}
pub(crate) fn litellm_metadata(kwargs: &IndexMap<String, Json>) -> Params {
    match kwargs.get("litellm_metadata") {
        Some(Json::Object(fields)) => kwargs_pairs(fields).collect(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Params::new()
        }
    }
}
pub(crate) fn poll_credentials(
    kwargs: &IndexMap<String, Json>,
) -> (Option<SecretString>, Option<String>) {
    let api_key = kwarg_text(kwargs, "api_key").map(SecretString::from);
    let api_base = kwarg_text(kwargs, "api_base");
    (api_key, api_base)
}
fn kwarg_text(kwargs: &IndexMap<String, Json>, name: &str) -> Option<String> {
    match kwargs.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
