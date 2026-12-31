use betterlite_context::owned_parameter_names::owned_names;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::{
    ParameterError, ParameterPolicy, TYPED_PARAMETER_NAMES, classification,
};
use betterlite_prompts::arguments::json::{Json, Object};
use indexmap::IndexMap;
use serde_json::Value;

use crate::chat::ChatRequest;
use crate::openai_base_config::Object as Params;
use crate::text_completion_request::CompletionRequest;

pub(super) fn merge_body(request: &CompletionRequest, params: &mut Params) {
    if let Some(Value::Object(raw)) = request.passthrough.get("extra_body") {
        let mut extra = raw.clone();
        let controls = owned_names();
        extra.retain(|name, _| provider_field(name, &controls));
        if let Some(Value::Object(guided)) = params.remove("extra_body") {
            extra.extend(guided);
        }
        params.insert("extra_body".to_owned(), Value::Object(extra));
    }
}

fn provider_field(name: &str, controls: &[String]) -> bool {
    !classification::RESERVED_PARAMETER_NAMES.contains(&name)
        && (name == "metadata" || !controls.iter().any(|key| key == name))
}

pub fn take_standard(optional: &mut Object) -> Object {
    optional
        .extract_if(.., |name, _| {
            classification::CHAT_STANDARD_PARAMETER_NAMES.contains(&name.as_str())
        })
        .collect()
}

pub fn merge_extras(optional: &mut Object, drops: &[String]) {
    let text = ["best_of", "echo"].map(|name| optional.shift_remove_entry(name));
    if drops.iter().any(|name| name == "extra_body") {
        optional.shift_remove("extra_body");
        return;
    }
    let body = optional
        .entry("extra_body".to_owned())
        .or_insert_with(|| Json::Object(Object::new()));
    if let Json::Object(extra) = body {
        extra.extend(text.into_iter().flatten());
        let controls = owned_names();
        extra.retain(|name, _| provider_field(name, &controls) && !drops.contains(name));
    }
}

pub fn restore(mapped: &mut Object, input: Object, policy: &ParameterPolicy) {
    for (name, value) in input {
        if policy.allowed_openai_params.contains(&name) {
            mapped.entry(name).or_insert(value);
        }
    }
}

// The base mapper has to wait for the live API version. Only that branch retains the policy through credential resolution.
pub fn take_policy(optional: &mut Object) -> Result<Option<ParameterPolicy>, serde_json::Error> {
    if !optional.contains_key("drop_params") {
        return Ok(None);
    }
    let fields = optional
        .extract_if(.., |name, _| {
            matches!(
                name.as_str(),
                "drop_params" | "allowed_openai_params" | "additional_drop_params"
            )
        })
        .collect();
    serde_json::from_value(serde_json::to_value(Json::Object(fields))?)
}

pub fn validation_fields(fields: &mut IndexMap<String, JsonValue>) {
    fields.shift_remove("extra_body");
    // Text logprobs carries a depth on the wire, but the shared chat validator reads a flag.
    if let Some(depth @ JsonValue::Number(_)) = fields.get_mut("logprobs") {
        *depth = JsonValue::Bool(true);
    }
}

pub fn provider_fields(
    extra: Option<JsonValue>,
    policy: &ParameterPolicy,
) -> Result<Params, ParameterError> {
    let drops = &policy.additional_drop_params;
    if drops.iter().any(|name| name == "extra_body") {
        return Ok(Params::new());
    }
    let Some(value) = extra.filter(|entry| !matches!(entry, JsonValue::Null)) else {
        return Ok(Params::new());
    };
    let JsonValue::Object(mut fields) = value else {
        return Err(ParameterError::NotAnObject {
            name: "extra_body".to_owned(),
        });
    };
    let controls = owned_names();
    fields.retain(|name, _| provider_field(name, &controls) && !drops.contains(name));
    serde_json::to_value(fields)
        .and_then(serde_json::from_value)
        .map_err(|source| ParameterError::Encode { source })
}

const OPENAI_OVERRIDES: &str = "_text_openai_overrides";

// OpenAI's identity mapping carries typed fields directly. Keep their overrides separate until the bridge has mapped the text fields.
pub fn stage_openai(kwargs: &mut IndexMap<String, Value>, provider: &str, defaults: &[String]) {
    kwargs.shift_remove(OPENAI_OVERRIDES);
    if provider != "openai" {
        return;
    }
    let Some(Value::Object(body)) = kwargs.get_mut("extra_body") else {
        return;
    };
    let mut overrides = Params::new();
    for &name in TYPED_PARAMETER_NAMES {
        if let Some(value) = body.remove(name) {
            overrides.insert(name.to_owned(), value);
        }
    }
    let drops = kwargs
        .get("additional_drop_params")
        .and_then(Value::as_array);
    let dropped = |name: &str| {
        drops.map_or_else(
            || defaults.iter().any(|key| key == name),
            |keys| keys.iter().any(|key| key == name),
        )
    };
    if dropped("extra_body") {
        return;
    }
    overrides.retain(|name, _| {
        name != "stream" && !dropped(name) && !dropped(&format!("extra_body.{name}"))
    });
    if !overrides.is_empty() {
        kwargs.insert(OPENAI_OVERRIDES.to_owned(), Value::Object(overrides));
    }
}

pub(super) fn apply_openai(
    request: &CompletionRequest,
    mut chat: ChatRequest,
) -> Result<ChatRequest, serde_json::Error> {
    let Some(Value::Object(overrides)) = request.passthrough.get(OPENAI_OVERRIDES) else {
        return Ok(chat);
    };
    for (name, value) in overrides {
        match name.as_str() {
            "temperature" => chat.temperature = serde_json::from_value(value.clone())?,
            "top_p" => chat.top_p = serde_json::from_value(value.clone())?,
            "presence_penalty" => chat.presence_penalty = serde_json::from_value(value.clone())?,
            "frequency_penalty" => chat.frequency_penalty = serde_json::from_value(value.clone())?,
            "n" => chat.choice_count = serde_json::from_value(value.clone())?,
            "max_tokens" => chat.max_tokens = serde_json::from_value(value.clone())?,
            "seed" => chat.seed = serde_json::from_value(value.clone())?,
            "stop" => chat.stop = serde_json::from_value(value.clone())?,
            "user" => chat.user = serde_json::from_value(value.clone())?,
            _ if TYPED_PARAMETER_NAMES.contains(&name.as_str()) => {
                chat.passthrough.insert(name.clone(), value.clone());
            }
            _ => {}
        }
    }
    Ok(chat)
}
