use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::table_ops::DEFAULT_ACQUIRE_TIMEOUT;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

// LiteLLM's config as the persisted rows hold it: the values a save writes and the baseline it diffs against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigSnapshot {
    pub values: BTreeMap<String, JsonValue>,
    pub baseline: Option<BTreeMap<String, JsonValue>>,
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LitellmSettingUpdate {
    pub key: &'static str,
    pub value: JsonValue,
}

// All cost keys share a configuration row, so a PATCH owns the writer from reload through publication.
pub struct CostWriter(Arc<Semaphore>);

impl Default for CostWriter {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(1)))
    }
}

impl CostWriter {
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, ConfigOverlayPortError> {
        let permit = Arc::clone(&self.0).acquire_owned();
        timeout(DEFAULT_ACQUIRE_TIMEOUT, permit)
            .await
            .map_err(|_elapsed| ConfigOverlayPortError::Save)?
            .map_err(|_error| ConfigOverlayPortError::Save)
    }
}

// B8379 keeps the reload and B8380 the save in the binary crate this crate cannot depend on, so the cost routes reach them through this port.
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    async fn acquire_writer(&self) -> Result<OwnedSemaphorePermit, ConfigOverlayPortError>;

    fn database_connected(&self) -> bool;

    async fn store_model_in_db(&self) -> bool;

    fn block_unpriced(&self) -> bool;

    async fn reload_config(&self) -> Result<ConfigSnapshot, ConfigOverlayPortError>;

    async fn save_config(&self, config: &mut ConfigSnapshot) -> Result<(), ConfigOverlayPortError>;

    fn publish_setting(&self, update: LitellmSettingUpdate);
}
