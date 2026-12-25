use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    PortFailure, PublicGroupConfigWriter,
};
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
use betterlite_server_mcp::proxy_config_state::litellm_settings::set_litellm_setting;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tokio::sync::Mutex as AsyncMutex;

mod tests;

const PUBLIC_AGENT_GROUPS: &str = "public_agent_groups";

// proxy_config.get_config, then save_config, over the live config the settings routes lock, so the next save diffs against this one
pub struct LiveConfigWriter {
    pub config: Arc<AsyncMutex<ProxyConfigState>>,
    // None without a database: save_config then rewrites the config file, as LiteLLM's does without prisma_client
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
}

#[async_trait]
impl PublicGroupConfigWriter for LiveConfigWriter {
    async fn save_public_groups(&self, groups: &[String]) -> Result<(), PortFailure> {
        // one lock across the read and the save, so a settings write in between cannot be lost
        let mut state = self.config.lock().await;
        let mut values = state.snapshot();
        let list = groups.iter().cloned().map(JsonValue::String).collect();
        set_litellm_setting(&mut values, PUBLIC_AGENT_GROUPS, JsonValue::Array(list)).map_err(
            |source| PortFailure {
                source: Box::new(source),
            },
        )?;
        let mut new_config = ConfigWithBaseline::from_values(values);
        // both make_public routes call save_config(new_config=config), so include_env_vars keeps its False default
        save_config(&mut state, &mut new_config, false, self.database.as_deref())
            .await
            .map_err(|source| PortFailure {
                source: Box::new(source),
            })
    }
}
