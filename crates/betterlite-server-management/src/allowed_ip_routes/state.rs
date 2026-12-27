use std::sync::{Arc, LockResult, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::SettingsStore;

use super::audit::ConfigAudit;
use super::error::AllowedIpError;
use super::overlay::ConfigOverlayPort;
use super::service::{RuntimeEdit, edit_runtime};

#[derive(Clone)]
pub struct AllowedIpState {
    pub overlay: Arc<dyn ConfigOverlayPort>,
    pub general_settings: Arc<dyn AllowedIpSettings>,
    pub audit: Arc<dyn ConfigAudit>,
    pub database_connected: bool,
    pub store_model_in_db: bool,
}

// The composition replaces the persistence overlay, but the runtime list stays with its owner.
#[async_trait]
pub trait AllowedIpSettings: Send + Sync {
    fn lock(&self) -> LockResult<MutexGuard<'_, SettingsStore>>;

    async fn edit_ips(
        &self,
        ip: &str,
        edit: RuntimeEdit,
        storage: bool,
    ) -> Result<bool, AllowedIpError>;
}

#[async_trait]
impl AllowedIpSettings for Mutex<SettingsStore> {
    fn lock(&self) -> LockResult<MutexGuard<'_, SettingsStore>> {
        Mutex::lock(self)
    }

    async fn edit_ips(
        &self,
        ip: &str,
        edit: RuntimeEdit,
        storage: bool,
    ) -> Result<bool, AllowedIpError> {
        let mut store = self.lock().unwrap_or_else(PoisonError::into_inner);
        edit_runtime(&mut store, ip, edit)?;
        Ok(storage)
    }
}
