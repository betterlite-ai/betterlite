use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::failure;
use super::super::ports::CompletionService;
use super::MODEL_FIELD;
use crate::guardrails::callback_caps::errors::ProxyException;

// completion_model or user_model, whichever is set, then the request's model; user_model wins over both
pub(super) fn select_model(
    service: &CompletionService,
    data: &mut JsonMap,
) -> Result<(), ProxyException> {
    let request_model = match data.get(MODEL_FIELD) {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::String(text)) => Some(text.clone()),
        Some(_other) => {
            return Err(failure::with_status(
                "model must be a string".to_owned(),
                400_u16,
            ));
        }
    };
    let completion_model = service
        .general_settings
        .get("completion_model")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let chosen = service
        .user_model
        .clone()
        .or(completion_model)
        .or(request_model);
    data.insert(
        MODEL_FIELD.to_owned(),
        chosen.map_or(JsonValue::Null, JsonValue::String),
    );
    Ok(())
}

// the CLI flags override what the request and the enrichment left in data
pub(super) fn apply_cli_overrides(service: &CompletionService, data: &mut JsonMap) {
    if let Some(value) = service.cli.temperature {
        data.insert("temperature".to_owned(), JsonValue::from(value));
    }
    if let Some(value) = service.cli.request_timeout {
        data.insert("request_timeout".to_owned(), JsonValue::from(value));
    }
    if let Some(value) = service.cli.max_tokens {
        data.insert("max_tokens".to_owned(), JsonValue::from(value));
    }
    if let Some(value) = service.cli.api_base.as_ref() {
        data.insert("api_base".to_owned(), JsonValue::String(value.clone()));
    }
}

// the global model_alias_map first, then the key's own aliases over its result
pub(super) fn apply_aliases(service: &CompletionService, key: &UserAPIKeyAuth, data: &mut JsonMap) {
    let global_name = data
        .get(MODEL_FIELD)
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    if let Some(name) = global_name.as_deref()
        && let Some(mapped) = service.model_alias_map.get(name)
    {
        data.insert(MODEL_FIELD.to_owned(), JsonValue::String(mapped.clone()));
    }
    let aliased_name = data
        .get(MODEL_FIELD)
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let aliases = key_aliases(key);
    if let Some(name) = aliased_name.as_deref()
        && let Some(mapped) = aliases.as_ref().and_then(|map| map.get(name))
    {
        data.insert(MODEL_FIELD.to_owned(), JsonValue::String(mapped.clone()));
    }
}

// user_api_key_dict.aliases, read through the key's serde form since the field itself is crate-private
fn key_aliases(key: &UserAPIKeyAuth) -> Option<BTreeMap<String, String>> {
    let serialized = serde_json::to_value(key).ok()?;
    let aliases = serialized.get("aliases")?;
    serde_json::from_value(aliases.clone()).ok()
}
