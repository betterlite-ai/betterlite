use std::collections::BTreeSet;

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::owned_parameter_names::{INTERNAL_KWARG_PREFIX, owned_names};
use betterlite_core::api::request_intake::controls::UNTRUSTED_ROOT_CONTROL_FIELDS;
use betterlite_core::api::request_intake::handoff::{
    FAILURE_CALLBACK_KEY, SUCCESS_CALLBACK_KEY, TRUSTED_CALLBACK_VARS_FIELD,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::request::ROUTER_SETTINGS_OVERRIDE_FIELD;

const INTAKE_KEYS: [&str; 4] = ["api_version", "ttl", "drop_params", "extra_headers"];

pub(super) const REFUSED_KEYS: [&str; 5] = [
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
pub(super) fn provider_fields(
    data: &Object,
    accepted: impl IntoIterator<Item = &'static str>,
    include: impl Fn(&str) -> bool,
) -> Object {
    let secrets = data
        .get(TRUSTED_CALLBACK_VARS_FIELD)
        .and_then(JsonValue::as_object);
    let mut internal = internal_keys();
    for key in accepted {
        internal.remove(key);
    }
    let mut fields = Object::new();
    for (name, value) in data {
        let key = name.as_str();
        if key.starts_with(INTERNAL_KWARG_PREFIX)
            || internal.contains(key)
            || secrets.is_some_and(|vars| vars.contains_key(name))
        {
            continue;
        }
        if INTAKE_KEYS.contains(&key) || include(key) {
            fields.insert(name.clone(), value.clone());
        }
    }
    fields
}

// HTTP routes forward hook-added provider fields. Routing uses the step model, while
// the typed request keeps the original model for the response.
pub(crate) fn provider_body(
    client: &Object,
    data: &Object,
    accepted: impl IntoIterator<Item = &'static str>,
) -> Object {
    let mut fields = provider_fields(data, accepted, |key| key != "model");
    if let Some(model) = client.get("model") {
        fields.insert(String::from("model"), model.clone());
    }
    fields
}
