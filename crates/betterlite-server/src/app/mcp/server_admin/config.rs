mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore, StoredConfig};
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tokio::sync::RwLock;

pub(super) struct ProxyConfig {
    pub(super) proxy: RwLock<Arc<ProxyConfigState>>,
    pub(super) database: Option<Arc<dyn ConfigStateDatabase>>,
}

#[async_trait]
impl ConfigStore for ProxyConfig {
    async fn get_config(&self) -> Result<StoredConfig, ConfigStateError> {
        Ok(self.proxy.read().await.snapshot())
    }

    async fn save_config(&self, config: StoredConfig) -> Result<(), ConfigStateError> {
        // Stage each save outside the lock and advance the baseline only after persistence succeeds.
        let mut staged = {
            let proxy = self.proxy.read().await;
            ProxyConfigState {
                general_settings: proxy.general_settings.clone(),
                router_settings: proxy.router_settings.clone(),
                litellm_settings: proxy.litellm_settings.clone(),
                environment_variables: proxy.environment_variables.clone(),
                config_file_path: proxy.config_file_path.clone(),
                store_model_in_db: proxy.store_model_in_db,
                snapshot: proxy.snapshot(),
            }
        };
        // The handler treats a null section as absent, and the database diff needs the same baseline.
        if staged.snapshot.get("litellm_settings") == Some(&JsonValue::Null) {
            staged.snapshot.remove("litellm_settings");
        }
        let mut next = ConfigWithBaseline::from_values(config);
        save_config(&mut staged, &mut next, false, self.database.as_deref()).await?;
        staged.snapshot = next.values;
        *self.proxy.write().await = Arc::new(staged);
        Ok(())
    }
}
