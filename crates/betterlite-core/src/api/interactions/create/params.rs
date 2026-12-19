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
fn kwargs_pairs(source: &IndexMap<String, Json>) -> impl Iterator<Item = (String, JsonValue)> {
    source
        .iter()
        .map(|(name, value)| (name.clone(), json_to_value(value)))
}
pub(crate) fn params_from_kwargs(source: &IndexMap<String, Json>) -> Params {
    kwargs_pairs(source).collect()
}
pub(crate) fn object_value(source: &IndexMap<String, Json>) -> JsonValue {
    JsonValue::Object(kwargs_pairs(source).collect())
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
fn text(value: Option<&str>) -> JsonValue {
    value.map_or(JsonValue::Null, |text| JsonValue::Text(text.to_owned()))
}
fn flag(value: Option<bool>) -> JsonValue {
    value.map_or(JsonValue::Null, JsonValue::Bool)
}
fn copied(value: Option<&JsonValue>) -> JsonValue {
    value.cloned().unwrap_or(JsonValue::Null)
}
fn named<const N: usize>(entries: [(&str, JsonValue); N]) -> Params {
    Params::from(entries.map(|(name, value)| (name.to_owned(), value)))
}
fn request_params(request: &InteractionCreateRequest<'_>, input: Option<&JsonValue>) -> Params {
    named([
        ("model", text(request.model)),
        ("agent", text(request.agent)),
        ("input", copied(input)),
        ("tools", copied(request.tools)),
        ("system_instruction", text(request.system_instruction)),
        ("generation_config", copied(request.generation_config)),
        ("stream", flag(request.stream)),
        ("store", flag(request.store)),
        ("background", flag(request.background)),
        ("environment", copied(request.environment)),
        ("response_modalities", copied(request.response_modalities)),
        ("response_format", copied(request.response_format)),
        ("response_mime_type", text(request.response_mime_type)),
        (
            "previous_interaction_id",
            text(request.previous_interaction_id),
        ),
    ])
}
fn transport_params(request: &InteractionCreateRequest<'_>) -> Params {
    named([
        ("extra_headers", extra_headers_value(&request.extra_headers)),
        (
            "extra_body",
            request.extra_body.map_or(JsonValue::Null, params_value),
        ),
        ("timeout", timeout_value(request.timeout)),
        ("custom_llm_provider", text(request.custom_llm_provider)),
    ])
}
pub(crate) fn completion_kwargs(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    input: Option<&JsonValue>,
) -> Params {
    let mut params = request_params(request, input);
    params.extend(transport_params(request));
    params.insert("kwargs".to_owned(), object_value(stripped_kwargs));
    params
}
pub(crate) fn overlay_kwargs(params: &mut Params, stripped_kwargs: &IndexMap<String, Json>) {
    for (name, value) in stripped_kwargs {
        params.insert(name.clone(), json_to_value(value));
    }
}
pub(crate) fn litellm_metadata(kwargs: &IndexMap<String, Json>) -> Params {
    match kwargs.get("litellm_metadata") {
        Some(Json::Object(fields)) => params_from_kwargs(fields),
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
