mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore, StoredConfig};
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tokio::sync::Mutex;

// ProxyConfig.get_config and save_config over the one live config the settings routes lock, so a save moves the snapshot the next save diffs against
pub struct LiveConfigStore {
    pub config: Arc<Mutex<ProxyConfigState>>,
    // None without a database: save_config then rewrites the config file, as LiteLLM's does without prisma_client
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
}

#[async_trait]
impl ConfigStore for LiveConfigStore {
    async fn get_config(&self) -> Result<StoredConfig, ConfigStateError> {
        Ok(self.config.lock().await.snapshot())
    }

    async fn save_config(&self, config: StoredConfig) -> Result<(), ConfigStateError> {
        let mut new_config = ConfigWithBaseline::from_values(config);
        let mut state = self.config.lock().await;
        // make_public calls save_config(new_config=config), so include_env_vars keeps its False default
        save_config(&mut state, &mut new_config, false, self.database.as_deref()).await
    }
}
