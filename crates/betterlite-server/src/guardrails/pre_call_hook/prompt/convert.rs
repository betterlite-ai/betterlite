use betterlite_config::sections::settings::JsonValue;
use betterlite_context::non_default_params::Params;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::guardrails::callback_caps::errors::ProxyHookError;

// The workspace keeps several JSON types apart; these are the conversions prompt handling needs.
pub(super) fn to_decision(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(to_decision).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), to_decision(field)))
                .collect(),
        ),
    }
}

// The decisions and controls enums carry the same JSON tree, so serde moves a value between them.
pub(super) fn as_json<T, U>(value: &T) -> Result<U, ProxyHookError>
where
    T: Serialize,
    U: DeserializeOwned,
{
    match wire(value) {
        Ok(encoded) => serde_json::from_value(encoded)
            .map_err(|error| ProxyHookError::Other(error.to_string())),
        Err(error) => Err(error),
    }
}

pub(super) fn request_object(data: &JsonMap) -> JsonObject {
    let mut fields = JsonObject::new();
    for (name, value) in data {
        fields.insert(name.clone(), to_decision(value));
    }
    fields
}

pub(super) fn params_of(fields: &JsonObject) -> Result<Params, ProxyHookError> {
    let mut params = Params::new();
    for (name, value) in fields {
        params.insert(name.clone(), as_json(value)?);
    }
    Ok(params)
}

pub(super) fn object_of(params: &Params) -> Result<JsonObject, ProxyHookError> {
    let mut fields = JsonObject::new();
    for (name, value) in params {
        fields.insert(name.clone(), as_json(value)?);
    }
    Ok(fields)
}

pub(super) fn wire<T>(value: &T) -> Result<JsonValue, ProxyHookError>
where
    T: Serialize,
{
    match serde_json::to_value(value) {
        Ok(encoded) => Ok(encoded),
        Err(error) => Err(ProxyHookError::Other(error.to_string())),
    }
}
