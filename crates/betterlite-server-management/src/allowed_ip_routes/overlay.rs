use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;

pub type ConfigValues = BTreeMap<String, JsonValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigOverlayPortError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be reloaded")]
    Reload,
    #[error("the pass-through endpoints could not be served")]
    PassThrough,
}

// get_config and save_config live in the binary crate this crate cannot depend on, so the routes reach them through this port
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    async fn reload_config(&self) -> Result<ConfigValues, ConfigOverlayPortError>;

    async fn save_config(&self, config: ConfigValues) -> Result<(), ConfigOverlayPortError>;
}
