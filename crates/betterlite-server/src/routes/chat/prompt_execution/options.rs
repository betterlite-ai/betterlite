use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_intake::controls::UNTRUSTED_ROOT_CONTROL_FIELDS;
use betterlite_core::api::request_intake::handoff::{
    FAILURE_CALLBACK_KEY, SUCCESS_CALLBACK_KEY, TRUSTED_CALLBACK_VARS_FIELD,
};
use betterlite_models::params::classification::CHAT_STANDARD_PARAMETER_NAMES;
use betterlite_models::prompt_contracts::PromptParams;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::request::ROUTER_SETTINGS_OVERRIDE_FIELD;
use serde_path_to_error::Segment;

use super::ExecutionError;

const INTAKE_KEYS: [&str; 4] = ["api_version", "ttl", "drop_params", "extra_headers"];

// Pre-call also carries proxy credentials and logging fields. Only replay prompt and provider inputs.
fn provider_fields(original: &PromptParams, data: &Object) -> Object {
    let secrets = data
        .get(TRUSTED_CALLBACK_VARS_FIELD)
        .and_then(JsonValue::as_object);
    let mut fields = Object::new();
    for (name, value) in data {
        let key = name.as_str();
        if matches!(
            key,
            "metadata"
                | "litellm_metadata"
                | SUCCESS_CALLBACK_KEY
                | FAILURE_CALLBACK_KEY
                | ROUTER_SETTINGS_OVERRIDE_FIELD
        ) || secrets.is_some_and(|vars| vars.contains_key(name))
        {
            continue;
        }
        // Intake has already removed mock inputs that the authenticated key may not use.
        if UNTRUSTED_ROOT_CONTROL_FIELDS.contains(&key)
            && !matches!(
                key,
                "mock_response" | "mock_tool_calls" | "litellm_disabled_callbacks"
            )
        {
            continue;
        }
        if original.contains_key(key)
            || INTAKE_KEYS.contains(&key)
            || CHAT_STANDARD_PARAMETER_NAMES.contains(&key)
            || matches!(key, "model" | "messages")
        {
            fields.insert(name.clone(), value.clone());
        }
    }
    fields
}

pub(super) fn provider_request(
    original: &PromptParams,
    data: &Object,
) -> Result<ChatRequest, ExecutionError> {
    let fields = provider_fields(original, data);
    check_options(&fields)?;
    let mut request: ChatRequest = serde_path_to_error::deserialize(JsonValue::Object(fields))
        .map_err(|error| {
            let name = if let Some(Segment::Map { key }) = error.path().iter().next() {
                key.clone()
            } else {
                "messages".to_owned()
            };
            ExecutionError::Request {
                name,
                source: error.into_inner(),
            }
        })?;
    request.passthrough.shift_remove("enable_tag_filtering");
    check_headers(&request)?;
    Ok(request)
}

fn check_options(fields: &Object) -> Result<(), ExecutionError> {
    for name in [
        "api_version",
        "caching",
        "context_window_fallback_dict",
        "max_retries",
        "mock_delay",
        "mock_timeout",
        "enable_tag_filtering",
    ] {
        let Some(value) = fields.get(name).filter(|item| !item.is_null()) else {
            continue;
        };
        let valid = match name {
            "api_version" => value.is_string(),
            "context_window_fallback_dict" => value.is_object(),
            "max_retries" => value.is_u64(),
            "mock_delay" => value
                .as_f64()
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
                .is_some(),
            _ => value.is_boolean(),
        };
        if !valid {
            return Err(ExecutionError::Parameter { name });
        }
    }
    Ok(())
}

fn check_headers(request: &ChatRequest) -> Result<(), ExecutionError> {
    request
        .extra_headers()
        .map_err(|source| ExecutionError::Request {
            name: "extra_headers".to_owned(),
            source,
        })?;
    request
        .supplied_header_entries()
        .map_err(|source| ExecutionError::Request {
            name: "headers".to_owned(),
            source,
        })?;
    Ok(())
}
