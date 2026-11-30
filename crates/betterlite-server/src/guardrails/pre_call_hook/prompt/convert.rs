use betterlite_config::sections::settings::JsonValue;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue as ControlsValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use serde::Serialize;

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

pub(super) fn controls_of(value: &Json) -> ControlsValue {
    match value {
        Json::Null => ControlsValue::Null,
        Json::Bool(flag) => ControlsValue::Bool(*flag),
        Json::Number(number) => ControlsValue::Number(number.clone()),
        Json::Text(text) => ControlsValue::Text(text.clone()),
        Json::List(items) => ControlsValue::Array(items.iter().map(controls_of).collect()),
        Json::Object(fields) => ControlsValue::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), controls_of(field)))
                .collect(),
        ),
    }
}

pub(super) fn decision_of(value: &ControlsValue) -> Json {
    match value {
        ControlsValue::Null => Json::Null,
        ControlsValue::Bool(flag) => Json::Bool(*flag),
        ControlsValue::Number(number) => Json::Number(number.clone()),
        ControlsValue::Text(text) => Json::Text(text.clone()),
        ControlsValue::Array(items) => Json::List(items.iter().map(decision_of).collect()),
        ControlsValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, field)| (name.clone(), decision_of(field)))
                .collect(),
        ),
    }
}

pub(super) fn request_object(data: &JsonMap) -> JsonObject {
    let mut fields = JsonObject::new();
    for (name, value) in data {
        fields.insert(name.clone(), to_decision(value));
    }
    fields
}

pub(super) fn params_of(fields: &JsonObject) -> Params {
    let mut params = Params::new();
    for (name, value) in fields {
        params.insert(name.clone(), controls_of(value));
    }
    params
}

pub(super) fn object_of(params: &Params) -> JsonObject {
    let mut fields = JsonObject::new();
    for (name, value) in params {
        fields.insert(name.clone(), decision_of(value));
    }
    fields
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
