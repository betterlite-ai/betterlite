use std::collections::BTreeMap;
use std::num::FpCategory;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_env::EnvError;

use super::litellm_fields::{UI_FIELDS, UiLitellmField, default_value};
use super::ports::ConfigFieldRuntime;
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;

const USER_URL_ALLOWED_HOSTS: &str = "user_url_allowed_hosts";
const USER_URL_VALIDATION: &str = "user_url_validation";
const PROVIDER_ALLOWED_HOSTS: &str = "provider_url_destination_allowed_hosts";
const PROMPT_CACHING_FIELD: &str = "enable_anthropic_prompt_caching";
const PROMPT_CACHING_TTL_FIELD: &str = "anthropic_prompt_caching_ttl";
const PROMPT_CACHING_ENV: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";
const PROMPT_CACHING_TTL_ENV: &str = "LITELLM_ANTHROPIC_PROMPT_CACHING_TTL";

pub struct LiveFieldRuntime {
    overrides: Arc<RuntimeOverrides>,
    startup_values: BTreeMap<&'static str, JsonValue>,
}

impl LiveFieldRuntime {
    // resolved_settings already carries the startup values; missing UI fields fall back to module defaults
    #[must_use]
    pub fn new(
        overrides: Arc<RuntimeOverrides>,
        resolved_settings: BTreeMap<String, JsonValue>,
    ) -> Self {
        let startup_values = resolved_startup_values(resolved_settings);
        Self {
            overrides,
            startup_values,
        }
    }

    // startup construction with the lifespan's injected environment snapshot
    pub fn from_startup(
        overrides: Arc<RuntimeOverrides>,
        loaded_settings: BTreeMap<String, JsonValue>,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, EnvError> {
        let resolved = resolve_startup_settings(loaded_settings, environment)?;
        Ok(Self::new(overrides, resolved))
    }
}

// Module attributes start at their defaults or the prompt-caching environment; loaded litellm_settings then replace them
pub fn resolve_startup_settings(
    mut loaded_settings: BTreeMap<String, JsonValue>,
    environment: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, JsonValue>, EnvError> {
    let prompt_caching = prompt_caching_enabled(environment)?;
    UI_FIELDS
        .into_iter()
        .map(|field| {
            let value = match loaded_settings.remove(field.name) {
                Some(value) => value,
                None => startup_value(field, environment, prompt_caching),
            };
            Ok((field.name.to_owned(), value))
        })
        .collect()
}

fn resolved_startup_values(
    mut resolved_settings: BTreeMap<String, JsonValue>,
) -> BTreeMap<&'static str, JsonValue> {
    UI_FIELDS
        .into_iter()
        .map(|field| {
            let value = resolved_settings
                .remove(field.name)
                .unwrap_or_else(|| default_value(field));
            (field.name, value)
        })
        .collect()
}

fn startup_value(
    field: UiLitellmField,
    environment: &BTreeMap<String, String>,
    prompt_caching: bool,
) -> JsonValue {
    match field.name {
        PROMPT_CACHING_FIELD => JsonValue::Bool(prompt_caching),
        PROMPT_CACHING_TTL_FIELD => prompt_caching_ttl(environment),
        _ => default_value(field),
    }
}

// litellm/__init__.py reads LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING at import; betterlite_env::flag is the shared parser
fn prompt_caching_enabled(environment: &BTreeMap<String, String>) -> Result<bool, EnvError> {
    let Some(value) = environment.get(PROMPT_CACHING_ENV) else {
        return Ok(false);
    };
    match betterlite_env::flag(PROMPT_CACHING_ENV, value)? {
        Some(enabled) => Ok(enabled),
        None => Ok(false),
    }
}

// litellm/__init__.py reads LITELLM_ANTHROPIC_PROMPT_CACHING_TTL at import as "1h" or "5m", else leaving it unset
fn prompt_caching_ttl(environment: &BTreeMap<String, String>) -> JsonValue {
    match environment
        .get(PROMPT_CACHING_TTL_ENV)
        .map(|value| value.trim())
    {
        Some("5m") => JsonValue::String("5m".to_owned()),
        Some("1h") => JsonValue::String("1h".to_owned()),
        Some(_) | None => JsonValue::Null,
    }
}

impl ConfigFieldRuntime for LiveFieldRuntime {
    fn ui_litellm_field(&self, field: UiLitellmField) -> JsonValue {
        self.overrides
            .get(field.name)
            .or_else(|| self.startup_values.get(field.name).cloned())
            .unwrap_or_else(|| default_value(field))
    }

    fn set_ui_litellm_field(&self, field: UiLitellmField, value: JsonValue) {
        self.overrides.set(field.name, value);
    }

    fn apply_ssrf_settings(&self, general_settings: &BTreeMap<String, JsonValue>) {
        if let Some(hosts) = general_settings.get(USER_URL_ALLOWED_HOSTS)
            && let Err(error) = self.overrides.set_user_url_allowed_hosts(hosts.clone())
        {
            tracing::error!("{error}");
        }
        if let Some(enabled) = general_settings
            .get(USER_URL_VALIDATION)
            .and_then(normalize_user_url_validation)
        {
            self.overrides.set_user_url_validation(enabled);
        }
        if let Some(hosts) = general_settings.get(PROVIDER_ALLOWED_HOSTS)
            && let Err(error) = self.overrides.set_provider_url_allowed_hosts(hosts.clone())
        {
            tracing::error!("{error}");
        }
    }
}

// _normalize_user_url_validation: null and unrecognized strings leave the policy, other values use Python's bool()
fn normalize_user_url_validation(value: &JsonValue) -> Option<bool> {
    match value {
        JsonValue::Null => None,
        JsonValue::Bool(flag) => Some(*flag),
        JsonValue::String(text) => match text.trim().to_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        JsonValue::Number(number) => Some(
            number
                .as_f64()
                .is_some_and(|number_value| number_value.classify() != FpCategory::Zero),
        ),
        JsonValue::Array(items) => Some(!items.is_empty()),
        JsonValue::Object(entries) => Some(!entries.is_empty()),
    }
}

mod tests;
