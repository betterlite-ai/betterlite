use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

use betterlite_config::sections::settings::JsonValue;

// LITELLM_SETTINGS_SAFE_DB_OVERRIDES: the litellm_settings keys a stored row also sets on the running proxy
const SAFE_KEYS: [&str; 23] = [
    "default_internal_user_params",
    "default_team_params",
    "public_mcp_servers",
    "public_agent_groups",
    "public_model_groups",
    "public_model_groups_links",
    "cost_discount_config",
    "cost_margin_config",
    "block_requests_for_models_without_pricing",
    "budget_exceeded_throttle_percentage",
    "log_auth_failure_key_identity",
    "enable_anthropic_prompt_caching",
    "anthropic_prompt_caching_ttl",
    "openai_system_messages_first",
    "max_ui_session_budget",
    "budget_rollover",
    "mcp_tool_search",
    "turn_off_message_logging",
    "datadog_params",
    "datadog_llm_observability_params",
    "newrelic_params",
    "pointfive_params",
    "aws_sqs_callback_params",
];

#[derive(Default)]
pub struct RuntimeOverrides {
    values: RwLock<BTreeMap<&'static str, JsonValue>>,
    user_url_allowed_hosts: RwLock<Option<JsonValue>>,
    user_url_validation: RwLock<Option<bool>>,
    provider_url_allowed_hosts: RwLock<Option<JsonValue>>,
}

impl RuntimeOverrides {
    #[must_use]
    pub fn get(&self, key: &str) -> Option<JsonValue> {
        self.values
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    pub fn set(&self, key: &'static str, value: JsonValue) {
        if !SAFE_KEYS.contains(&key) {
            return;
        }
        self.values
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, value);
    }

    #[must_use]
    pub fn user_url_allowed_hosts(&self) -> Option<JsonValue> {
        self.user_url_allowed_hosts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_user_url_allowed_hosts(&self, hosts: JsonValue) {
        let mut slot = self
            .user_url_allowed_hosts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(hosts);
    }

    #[must_use]
    pub fn user_url_validation(&self) -> Option<bool> {
        let slot = self
            .user_url_validation
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        *slot
    }

    pub fn set_user_url_validation(&self, enabled: bool) {
        let mut slot = self
            .user_url_validation
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(enabled);
    }

    #[must_use]
    pub fn provider_url_allowed_hosts(&self) -> Option<JsonValue> {
        self.provider_url_allowed_hosts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_provider_url_allowed_hosts(&self, hosts: JsonValue) {
        let mut slot = self
            .provider_url_allowed_hosts
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = Some(hosts);
    }
}

#[cfg(test)]
mod tests;
