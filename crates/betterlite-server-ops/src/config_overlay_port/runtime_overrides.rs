use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, PoisonError, RwLock};

use betterlite_config::sections::provider_url_destination::Settings as ProviderUrlPolicy;
use betterlite_config::sections::provider_url_destination::pattern::AllowedDestination;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::user_url_policy::Settings as UserUrlPolicy;
use tokio::sync::Semaphore;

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

#[derive(thiserror::Error)]
#[error("the {field} setting must be a list of host strings")]
pub struct UrlHostListError {
    field: &'static str,
    #[source]
    source: serde_json::Error,
}

impl fmt::Debug for UrlHostListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UrlHostListError")
            .field("field", &self.field)
            .field("source", &"REDACTED")
            .finish()
    }
}

pub struct RuntimeOverrides {
    values: RwLock<BTreeMap<&'static str, JsonValue>>,
    warned: Mutex<BTreeMap<&'static str, JsonValue>>,
    // Ports using the same runtime must replay cost updates in database commit order.
    pub(crate) cost_writer: Semaphore,
    user_url_allowed_hosts: RwLock<Option<Vec<String>>>,
    user_url_validation: RwLock<Option<bool>>,
    provider_url_allowed_hosts: RwLock<Option<Vec<AllowedDestination>>>,
}

impl Default for RuntimeOverrides {
    fn default() -> Self {
        Self {
            values: RwLock::default(),
            warned: Mutex::default(),
            cost_writer: Semaphore::new(1),
            user_url_allowed_hosts: RwLock::default(),
            user_url_validation: RwLock::default(),
            provider_url_allowed_hosts: RwLock::default(),
        }
    }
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
    pub fn current<T, E, F>(&self, key: &'static str, startup: &T, parse: F) -> T
    where
        T: Clone,
        E: fmt::Display,
        F: Fn(&JsonValue) -> Result<T, E>,
    {
        let Some(stored) = self.get(key) else {
            return startup.clone();
        };
        match parse(&stored) {
            Ok(value) => value,
            Err(error) => {
                let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
                let first_refusal = warned.get(key) != Some(&stored);
                if first_refusal {
                    warned.insert(key, stored);
                }
                drop(warned);
                if first_refusal {
                    tracing::warn!(
                        "the stored {key} setting could not be read: {error}; using the startup value"
                    );
                }
                startup.clone()
            }
        }
    }

    #[must_use]
    pub fn user_url_allowed_hosts(&self) -> Option<Vec<String>> {
        self.user_url_allowed_hosts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_user_url_allowed_hosts(&self, hosts: JsonValue) -> Result<(), UrlHostListError> {
        set_host_list(
            "user_url_allowed_hosts",
            hosts,
            &self.user_url_allowed_hosts,
        )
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
    pub fn provider_url_allowed_hosts(&self) -> Option<Vec<AllowedDestination>> {
        self.provider_url_allowed_hosts
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_provider_url_allowed_hosts(&self, hosts: JsonValue) -> Result<(), UrlHostListError> {
        set_host_list(
            "provider_url_allowed_hosts",
            hosts,
            &self.provider_url_allowed_hosts,
        )
    }

    #[must_use]
    pub fn url_policy(&self) -> Option<UserUrlPolicy> {
        let validation = self.user_url_validation();
        let hosts = self.user_url_allowed_hosts();
        if validation.is_none() && hosts.is_none() {
            return None;
        }
        Some(UserUrlPolicy {
            user_url_validation: validation.unwrap_or(true),
            user_url_allowed_hosts: hosts.unwrap_or_default(),
        })
    }

    #[must_use]
    pub fn provider_url_policy(&self) -> Option<ProviderUrlPolicy> {
        self.provider_url_allowed_hosts()
            .map(|allowed_hosts| ProviderUrlPolicy { allowed_hosts })
    }
}

fn parse_host_list(field: &'static str, hosts: JsonValue) -> Result<Vec<String>, UrlHostListError> {
    if hosts.is_null() {
        return Ok(Vec::new());
    }
    serde_json::from_value(hosts).map_err(|source| UrlHostListError { field, source })
}

trait HostList: Sized {
    #[must_use]
    fn convert_hosts(hosts: Vec<String>) -> Vec<Self>;
}

impl HostList for String {
    fn convert_hosts(hosts: Vec<String>) -> Vec<Self> {
        hosts
    }
}

impl HostList for AllowedDestination {
    fn convert_hosts(hosts: Vec<String>) -> Vec<Self> {
        hosts
            .into_iter()
            .filter_map(|entry| Self::parse(&entry))
            .collect()
    }
}

fn set_host_list<T>(
    field: &'static str,
    hosts: JsonValue,
    slot: &RwLock<Option<Vec<T>>>,
) -> Result<(), UrlHostListError>
where
    T: HostList,
{
    let parsed = parse_host_list(field, hosts)?;
    let converted = T::convert_hosts(parsed);
    *slot.write().unwrap_or_else(PoisonError::into_inner) = Some(converted);
    Ok(())
}

mod tests;
