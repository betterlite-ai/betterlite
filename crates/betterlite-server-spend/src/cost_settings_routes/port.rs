use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;

// LiteLLM's config as the persisted rows hold it: the values a save writes and the baseline it diffs against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigSnapshot {
    pub values: BTreeMap<String, JsonValue>,
    pub baseline: Option<BTreeMap<String, JsonValue>>,
}

impl ConfigSnapshot {
    #[must_use]
    pub const fn from_values(values: BTreeMap<String, JsonValue>) -> Self {
        Self {
            values,
            baseline: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigOverlayPortError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be reloaded")]
    Reload,
    #[error("the config could not be saved")]
    Save,
}

// LiteLLM's litellm.<setting> assignment after a successful save.
#[derive(Clone, Debug, PartialEq)]
pub struct LitellmSettingUpdate {
    pub key: &'static str,
    pub value: JsonValue,
}

// B8379 keeps the reload and B8380 the save in the binary crate this crate cannot depend on, so the cost routes reach them through this port.
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    fn database_connected(&self) -> bool;

    fn store_model_in_db(&self) -> bool;

    fn block_unpriced(&self) -> bool;

    async fn reload_config(&self) -> Result<ConfigSnapshot, ConfigOverlayPortError>;

    async fn save_config(&self, config: &mut ConfigSnapshot) -> Result<(), ConfigOverlayPortError>;

    fn publish_setting(&self, update: LitellmSettingUpdate);
}
