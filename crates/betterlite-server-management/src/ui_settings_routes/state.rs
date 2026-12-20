use std::sync::Arc;

use crate::ui_settings_state::derived::PtuCostFlag;

use super::ports::{UiSettingsAudit, UiSettingsCache, UiSettingsConfig, UiSettingsStore};

#[derive(Clone)]
pub struct UiSettingsRoutesState {
    pub store: Option<Arc<dyn UiSettingsStore>>,
    pub config: Arc<dyn UiSettingsConfig>,
    pub cache: Arc<dyn UiSettingsCache>,
    pub audit: Arc<dyn UiSettingsAudit>,
    pub ptu: Arc<dyn PtuCostFlag>,
}
