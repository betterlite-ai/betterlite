use super::{budgets::TeamBudgets, references::References};
use crate::settings_services::ports::{ConfigAudit, LitellmSettingPublisher};
use async_trait::async_trait;
use betterlite_server_mcp::proxy_config_state::{
    database::ConfigStateDatabase, state::ProxyConfigState,
};
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct SignupState {
    pub config: Arc<dyn SettingsSource>,
    pub references: Option<Arc<dyn References>>,
    pub budgets: Arc<dyn TeamBudgets>,
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
    pub runtime: Arc<dyn LitellmSettingPublisher>,
    pub audit: Arc<dyn ConfigAudit>,
}

// Keep the live ownership and storage decisions, then release the lock before the overlay and database calls.
#[async_trait]
pub trait SettingsSource: Send + Sync {
    async fn settings_snapshot(&self) -> ProxyConfigState;
}

#[async_trait]
impl SettingsSource for Mutex<ProxyConfigState> {
    async fn settings_snapshot(&self) -> ProxyConfigState {
        let config = self.lock().await;
        snapshot(&config)
    }
}

#[async_trait]
impl SettingsSource for ProxyConfigState {
    async fn settings_snapshot(&self) -> ProxyConfigState {
        snapshot(self)
    }
}

fn snapshot(current: &ProxyConfigState) -> ProxyConfigState {
    ProxyConfigState {
        general_settings: current.general_settings.clone(),
        router_settings: current.router_settings.clone(),
        litellm_settings: current.litellm_settings.clone(),
        environment_variables: current.environment_variables.clone(),
        config_file_path: current.config_file_path.clone(),
        store_model_in_db: current.store_model_in_db,
        snapshot: current.snapshot(),
    }
}
