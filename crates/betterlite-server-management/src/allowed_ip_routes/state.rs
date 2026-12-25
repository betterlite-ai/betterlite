use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::SettingsStore;

use super::audit::ConfigAudit;
use super::overlay::ConfigOverlayPort;

#[derive(Clone)]
pub struct AllowedIpState {
    pub overlay: Arc<dyn ConfigOverlayPort>,
    pub general_settings: Arc<Mutex<SettingsStore>>,
    pub audit: Arc<dyn ConfigAudit>,
    pub database_connected: bool,
    pub store_model_in_db: bool,
}
