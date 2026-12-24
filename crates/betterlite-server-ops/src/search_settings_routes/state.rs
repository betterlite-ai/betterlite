use super::reload::SearchReload;
use crate::settings_services::ports::{ConfigAudit, LitellmSettingPublisher};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_server_mcp::proxy_config_state::{
    database::ConfigStateDatabase, state::ProxyConfigState,
};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Clone)]
pub struct SearchState {
    pub config: Arc<ProxyConfigState>,
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
    pub runtime: Arc<dyn LitellmSettingPublisher>,
    pub audit: Arc<dyn ConfigAudit>,
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
    pub reinitialize: Arc<dyn SearchReload>,
}
