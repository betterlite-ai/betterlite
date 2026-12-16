use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use secrecy::SecretString;
use std::sync::{Mutex, PoisonError};
use tokio_util::task::TaskTracker;
use tracing_subscriber::{Registry, filter::Targets, reload};
mod budget;
mod health;
mod redis;
mod shutdown;
mod startup;
mod tests;
const IN_MEMORY_CACHE_KIB: i64 = 1024_i64;
const VERBOSE_TARGETS: [&str; 3] = ["LiteLLM", "LiteLLM Router", "LiteLLM Proxy"];
const LANGFUSE_FLUSH_MS: u64 = 10_000_u64;
const GLOBAL_SPEND_DEADLINE_SECONDS: f64 = 5.0_f64;
const TEAM_BUDGET_DEADLINE_SECONDS: f64 = 5.0_f64;
const HEALTH_SAVE_DEADLINE_SECONDS: f64 = 5.0_f64;
const RNG_SEED_ERROR: &str = "the background job scheduler could not be seeded from the OS";
pub struct ProductionStartup {
    reload: reload::Handle<Targets, Registry>,
    tasks: TaskTracker,
    master_key: Mutex<Option<SecretString>>,
}
impl ProductionStartup {
    #[must_use]
    pub fn new(reload: reload::Handle<Targets, Registry>) -> Self {
        Self {
            reload,
            tasks: TaskTracker::new(),
            master_key: Mutex::new(None),
        }
    }
    pub(crate) fn cached_master_key(&self, config: &Config) -> Option<SecretString> {
        let slot = self.master_key.lock();
        let cached = slot.unwrap_or_else(PoisonError::into_inner).clone();
        cached.or_else(|| config.general_settings.master_key.clone())
    }
}
impl Drop for ProductionStartup {
    fn drop(&mut self) {
        self.tasks.close();
    }
}
#[derive(Debug, Default, Clone, Copy)]
pub struct ProductionShutdown;
pub(super) fn config_json(fields: &ConfigObject) -> JsonValue {
    JsonValue::Object(
        fields
            .iter()
            .map(|(key, value)| (key.clone(), config_json_value(value)))
            .collect(),
    )
}
fn config_json_value(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => JsonValue::Array(items.iter().map(config_json_value).collect()),
        ConfigValue::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), config_json_value(value)))
                .collect(),
        ),
    }
}
