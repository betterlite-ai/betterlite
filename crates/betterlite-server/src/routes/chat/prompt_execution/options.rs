use std::collections::BTreeSet;

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::owned_parameter_names::{INTERNAL_KWARG_PREFIX, owned_names};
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

const REFUSED_KEYS: [&str; 5] = [
    "caching",
    "context_window_fallback_dict",
    "max_retries",
    "mock_delay",
    "mock_timeout",
];

// Build the registry once per call instead of allocating it again for every keyword.
fn internal_keys() -> BTreeSet<String> {
    let mut keys: BTreeSet<_> = owned_names().into_iter().collect();
    keys.extend(UNTRUSTED_ROOT_CONTROL_FIELDS.map(str::to_owned));
    keys.extend(REFUSED_KEYS.map(str::to_owned));
    keys.extend(
        [
            SUCCESS_CALLBACK_KEY,
            FAILURE_CALLBACK_KEY,
            ROUTER_SETTINGS_OVERRIDE_FIELD,
            "context_management",
            "litellm_router",
            "litellm_params",
            "user_api_key_auth",
            "is_async",
            "_skip_mcp_handler",
            "base_url",
            "organization",
            "timeout",
        ]
        .map(str::to_owned),
    );
    // These are consumed by the chat bridge or provider policy, including intake-authorized mocks.
    for name in [
        "allowed_openai_params",
        "fallbacks",
        "headers",
        "stream_chunk_size",
        "mock_response",
        "mock_tool_calls",
    ]
    .into_iter()
    .chain(INTAKE_KEYS)
    {
        keys.remove(name);
    }
    keys
}

// Pre-call also carries proxy credentials and logging fields. Only replay prompt and provider inputs.
fn provider_fields(original: &PromptParams, data: &Object) -> Object {
    let secrets = data
        .get(TRUSTED_CALLBACK_VARS_FIELD)
        .and_then(JsonValue::as_object);
    let internal = internal_keys();
    let mut fields = Object::new();
    for (name, value) in data {
        let key = name.as_str();
        if key.starts_with(INTERNAL_KWARG_PREFIX)
            || internal.contains(key)
            || secrets.is_some_and(|vars| vars.contains_key(name))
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
    check_options(data)?;
    let fields = provider_fields(original, data);
    let request: ChatRequest = serde_path_to_error::deserialize(JsonValue::Object(fields))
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
    check_headers(&request)?;
    Ok(request)
}

fn check_options(fields: &Object) -> Result<(), ExecutionError> {
    for name in REFUSED_KEYS {
        if fields.get(name).is_some_and(|value| !value.is_null()) {
            return Err(ExecutionError::Parameter { name });
        }
    }
    if !matches!(
        fields.get("api_version"),
        None | Some(JsonValue::Null | JsonValue::String(_))
    ) {
        return Err(ExecutionError::Parameter {
            name: "api_version",
        });
    }
    if !matches!(
        fields.get("enable_tag_filtering"),
        None | Some(JsonValue::Null | JsonValue::Bool(_))
    ) {
        return Err(ExecutionError::Parameter {
            name: "enable_tag_filtering",
        });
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
