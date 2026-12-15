use std::collections::BTreeMap;
use std::num::FpCategory;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;

use super::litellm_fields::UiLitellmField;
use super::ports::ConfigFieldRuntime;
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;

const USER_URL_ALLOWED_HOSTS: &str = "user_url_allowed_hosts";
const USER_URL_VALIDATION: &str = "user_url_validation";
const PROVIDER_ALLOWED_HOSTS: &str = "provider_url_destination_allowed_hosts";

pub struct LiveFieldRuntime {
    overrides: Arc<RuntimeOverrides>,
    loaded_settings: BTreeMap<String, JsonValue>,
}

impl LiveFieldRuntime {
    // loaded_settings is the config file's litellm_settings, which LiteLLM setattr's onto the module at load
    #[must_use]
    pub const fn new(
        overrides: Arc<RuntimeOverrides>,
        loaded_settings: BTreeMap<String, JsonValue>,
    ) -> Self {
        Self {
            overrides,
            loaded_settings,
        }
    }
}

impl ConfigFieldRuntime for LiveFieldRuntime {
    fn ui_litellm_field(&self, field: UiLitellmField) -> JsonValue {
        self.overrides
            .get(field.name)
            .or_else(|| self.loaded_settings.get(field.name).cloned())
            .unwrap_or(JsonValue::Null)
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
