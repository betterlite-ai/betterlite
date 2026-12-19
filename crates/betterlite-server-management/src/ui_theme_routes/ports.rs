use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::identity::CallerIdentity;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReloadedConfig {
    pub values: BTreeMap<String, JsonValue>,
    pub baseline: Option<BTreeMap<String, JsonValue>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigOverlayPortError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be reloaded")]
    Reload,
    #[error("the pass-through endpoints could not be served")]
    PassThrough,
}

// B8379's port lives above this crate, so the route takes the reload half it needs through this twin
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    async fn reload_config(&self) -> Result<ReloadedConfig, ConfigOverlayPortError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ThemeStorageError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be saved")]
    Save,
}

// B8380's save_config and save_environment_variables, which only the binary crate reach
#[async_trait]
pub trait ThemeStorage: Send + Sync {
    fn store_model_in_db(&self) -> bool;

    async fn save_config(&self, config: ReloadedConfig) -> Result<(), ThemeStorageError>;

    async fn save_environment_variables(
        &self,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), ThemeStorageError>;
}

#[derive(Debug)]
pub struct ThemeAuditEntry {
    pub before: Option<JsonValue>,
    pub after: JsonValue,
    pub caller: CallerIdentity,
}

// B065's bounded config audit queue
#[async_trait]
pub trait ThemeAudit: Send + Sync {
    async fn record_theme_update(&self, entry: ThemeAuditEntry);
}
