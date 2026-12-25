#![cfg(test)]

use crate::{
    db_settings_reload::SettingsReloadError,
    search_settings_routes::{decode::SearchKind, reload::SearchReload},
};
use async_trait::async_trait;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_server_base::audit_events::{identity::CallerIdentity, record::AuditLogRecord};
use betterlite_server_management::{
    allowed_ip_routes::{audit::ConfigAudit, overlay as ips},
    audit::service::AuditSubmission,
    config_override_support::audit::ConfigOverrideAudit,
    jobs::ptu::attribution::PtuAttribution,
    sso_settings_routes::state::StoreModelInDb,
    ui_settings_routes::ports::{UiSettingsAudit, UiSettingsCache, UiSettingsStore},
    ui_settings_state::derived::PtuCostFlag,
    ui_theme_routes::ports as theme,
};
use betterlite_server_spend::cost_settings_routes::port as cost;
use chrono::{DateTime, FixedOffset};
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::OwnedSemaphorePermit;

#[derive(Default)]
pub(crate) struct Ports {
    writer: cost::CostWriter,
    pub(crate) fail_writer: AtomicBool,
    pub(crate) database: AtomicBool,
    pub(crate) enabled: AtomicBool,
    pub(crate) unpriced: AtomicBool,
    pub(crate) costs: Mutex<Vec<cost::ConfigSnapshot>>,
    pub(crate) ips: Mutex<Vec<ips::ConfigValues>>,
    pub(crate) published: Mutex<Vec<cost::LitellmSettingUpdate>>,
}

#[async_trait]
impl cost::ConfigOverlayPort for Ports {
    async fn acquire_writer(&self) -> Result<OwnedSemaphorePermit, cost::ConfigOverlayPortError> {
        if self.fail_writer.load(Ordering::SeqCst) {
            return Err(cost::ConfigOverlayPortError::Save);
        }
        self.writer.acquire().await
    }

    fn database_connected(&self) -> bool {
        self.database.load(Ordering::SeqCst)
    }
    async fn store_model_in_db(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }
    fn block_unpriced(&self) -> bool {
        self.unpriced.load(Ordering::SeqCst)
    }
    async fn reload_config(&self) -> Result<cost::ConfigSnapshot, cost::ConfigOverlayPortError> {
        panic!("the shared overlay must reload")
    }
    async fn save_config(
        &self,
        config: &mut cost::ConfigSnapshot,
    ) -> Result<(), cost::ConfigOverlayPortError> {
        self.costs.lock().unwrap().push(config.clone());
        Ok(())
    }
    fn publish_setting(&self, update: cost::LitellmSettingUpdate) {
        self.published.lock().unwrap().push(update);
    }
}

#[async_trait]
impl ips::ConfigOverlayPort for Ports {
    async fn reload_config(&self) -> Result<ips::ConfigValues, ips::ConfigOverlayPortError> {
        panic!("the shared overlay must reload")
    }
    async fn save_config(
        &self,
        config: ips::ConfigValues,
    ) -> Result<(), ips::ConfigOverlayPortError> {
        self.ips.lock().unwrap().push(config);
        Ok(())
    }
}

impl ConfigAudit for Ports {
    fn new_record_id(&self) -> String {
        "id".to_owned()
    }
    fn record_time(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
    }
    fn submit(&self, _record: AuditLogRecord) -> AuditSubmission {
        AuditSubmission::Disabled
    }
}
impl ConfigOverrideAudit for Ports {
    fn new_record_id(&self) -> String {
        "id".to_owned()
    }
    fn record_time(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
    }
    fn submit(&self, _record: AuditLogRecord) -> AuditSubmission {
        AuditSubmission::Disabled
    }
}
impl StoreModelInDb for Ports {
    fn enabled(&self) -> bool {
        false
    }
}
#[async_trait]
impl UiSettingsStore for Ports {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError> {
        Ok(None)
    }
    async fn upsert_ui_settings(&self, _settings: &str) -> Result<(), TableError> {
        panic!("the composition fixture must not save UI settings")
    }
}
#[async_trait]
impl UiSettingsCache for Ports {
    async fn store(&self, _settings: &UiSettingsDict, _ttl: f64) {}
}
impl UiSettingsAudit for Ports {
    fn schedule_patch(
        &self,
        _before: &UiSettingsDict,
        _after: &UiSettingsDict,
        _caller: &CallerIdentity,
    ) {
    }
}
#[async_trait]
impl PtuAttribution for Ports {
    async fn enabled(&self) -> bool {
        false
    }
}
impl PtuCostFlag for Ports {
    fn configured(&self) -> bool {
        false
    }
}
#[async_trait]
impl theme::ThemeStorage for Ports {
    fn store_model_in_db(&self) -> bool {
        false
    }
    async fn save_config(
        &self,
        _config: theme::ReloadedConfig,
    ) -> Result<(), theme::ThemeStorageError> {
        Ok(())
    }
    async fn save_environment_variables(
        &self,
        _changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), theme::ThemeStorageError> {
        Ok(())
    }
}
#[async_trait]
impl theme::ThemeAudit for Ports {
    async fn record_theme_update(&self, _entry: theme::ThemeAuditEntry) {}
}

#[async_trait]
impl SearchReload for Ports {
    async fn reload(&self, _kind: SearchKind) -> Result<(), SettingsReloadError> {
        panic!("the construction fixture must not reinitialize search settings")
    }
}
