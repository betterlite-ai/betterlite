use super::reload::SearchReload;
use crate::settings_services::ports::{ConfigAudit, LitellmSettingPublisher};
use crate::signup_defaults_routes::state::SettingsSource;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
use std::sync::{Arc, RwLock};

#[derive(Clone)]
pub struct SearchState {
    pub config: Arc<dyn SettingsSource>,
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
    pub runtime: Arc<dyn LitellmSettingPublisher>,
    pub audit: Arc<dyn ConfigAudit>,
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
    pub reinitialize: Arc<dyn SearchReload>,
}
