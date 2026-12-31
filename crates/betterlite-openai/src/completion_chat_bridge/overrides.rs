use betterlite_context::owned_parameter_names::Owner;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::{
    ParameterError, ParameterPolicy, TYPED_PARAMETER_NAMES, classification,
};
use betterlite_prompts::arguments::json::{Json, Object};
use indexmap::IndexMap;
use serde_json::Value;

use crate::chat::deployment::ChatDeployment;
use crate::openai_base_config::Object as Params;
use crate::text_completion_execution::request::LISTS;
use crate::text_completion_request::CompletionRequest;

pub(super) fn merge_body(request: &CompletionRequest, params: &mut Params) {
    if let Some(Value::Object(raw)) = request.passthrough.get("extra_body") {
        let mut extra = raw.clone();
        extra.retain(|name, _| provider_field(name));
        if let Some(Value::Object(guided)) = params.remove("extra_body") {
            extra.extend(guided);
        }
        params.insert("extra_body".to_owned(), Value::Object(extra));
    }
}

fn provider_field(name: &str) -> bool {
    const CONTROLS: &str = "base_model model_info provider_affinity_header azure_ad_token s3_access_key_id s3_secret_access_key";
    !classification::RESERVED_PARAMETER_NAMES.contains(&name)
        && !CONTROLS.split_whitespace().any(|key| key == name)
        && !Owner::ProviderConnection
            .record()
            .fields
            .iter()
            .any(|field| field.name == name)
}

pub fn take_standard(optional: &mut Object) -> Object {
    // Azure builds a schema tool before appending caller tools and applying the explicit choice.
    classification::CHAT_STANDARD_PARAMETER_NAMES
        .iter()
        .filter_map(|name| optional.shift_remove_entry(*name))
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
        extra.retain(|name, _| provider_field(name) && !drops.contains(name));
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
    let fields = LISTS
        .into_iter()
        .chain(["drop_params"])
        .filter_map(|name| optional.shift_remove_entry(name))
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
    fields.retain(|name, _| provider_field(name) && !drops.contains(name));
    serde_json::to_value(fields)
        .and_then(serde_json::from_value)
        .map_err(|source| ParameterError::Encode { source })
}

// Keep typed overrides outside chat validation until the provider has mapped the standard parameters.
pub fn take_openai(fields: &mut IndexMap<String, Value>, drops: &[String]) -> Value {
    let Some(Value::Object(body)) = fields.get_mut("extra_body") else {
        return Value::Null;
    };
    let mut extra: Params = TYPED_PARAMETER_NAMES
        .iter()
        .filter_map(|name| body.remove_entry(*name))
        .collect();
    if drops.iter().any(|name| name == "extra_body") {
        return Value::Null;
    }
    extra.retain(|name, _| {
        name != "stream" && !drops.contains(name) && !drops.contains(&format!("extra_body.{name}"))
    });
    Value::Object(extra)
}

pub fn depth_flag(
    request: &CompletionRequest,
    deployment: &ChatDeployment,
    supported: &[String],
    drops: &[String],
) -> Result<Option<bool>, ParameterError> {
    let key = String::from("logprobs");
    let fields = &request.passthrough;
    let allowed = fields
        .get("allowed_openai_params")
        .and_then(Value::as_array);
    if supported.contains(&key)
        || allowed.is_some_and(|list| list.iter().any(|name| name == "logprobs"))
    {
        return Ok(Some(true));
    }
    let drop = fields.get("drop_params").and_then(Value::as_bool);
    let enabled = drop.or(deployment.drop_policy.drop_params) == Some(true);
    if deployment.global_drop_params || enabled || drops.contains(&key) {
        return Ok(None);
    }
    Err(ParameterError::Unsupported {
        model: deployment.litellm_model.clone(),
        names: vec![key],
    })
}

pub fn drop_paths(
    request: &CompletionRequest,
    deployment: &ChatDeployment,
) -> Result<Vec<String>, serde_json::Error> {
    match request.passthrough.get("additional_drop_params") {
        Some(value) if !value.is_null() => serde_json::from_value(value.clone()),
        Some(_) | None => Ok(deployment.drop_policy.additional_drop_params.clone()),
    }
}

pub fn apply_openai(
    body: &mut Vec<u8>,
    depth: Option<i64>,
    fields: Option<JsonValue>,
) -> Result<(), serde_json::Error> {
    let mut mapped: Params = serde_json::from_slice(body)?;
    // Only restore the text depth if the chat policy kept the validation flag.
    if let (Some(count), Some(flag)) = (depth, mapped.get_mut("logprobs")) {
        *flag = Value::from(count);
    }
    if let Value::Object(extra) = serde_json::to_value(fields)? {
        mapped.extend(extra);
    }
    *body = serde_json::to_vec(&mapped)?;
    Ok(())
}
