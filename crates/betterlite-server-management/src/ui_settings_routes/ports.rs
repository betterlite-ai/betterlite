use async_trait::async_trait;
use betterlite_config::sections::settings::settings_resolution::FieldSource;
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_server_base::audit_events::identity::CallerIdentity;

use crate::jobs::ptu::attribution::PtuAttribution;
use crate::ui_settings_state::derived::PtuCostFlag;

// The LiteLLM_UISettings row, read and written with the row id the two handlers use.
#[async_trait]
pub trait UiSettingsStore: Send + Sync {
    async fn stored_ui_settings(&self) -> Result<Option<String>, TableError>;

    async fn upsert_ui_settings(&self, settings: &str) -> Result<(), TableError>;
}

// general_settings as the handlers see it: the effective values, the runtime flags they write back, and provenance.
pub trait UiSettingsConfig: Send + Sync {
    fn store_model_in_db(&self) -> bool;

    fn allowlisted_settings(&self) -> UiSettingsDict;

    fn general_settings(&self) -> UiSettingsDict;

    fn apply_runtime(&self, settings: &UiSettingsDict);

    fn source(&self, key: &str, value: &JsonValue, ptu: &dyn PtuCostFlag) -> FieldSource;
}

// user_api_key_cache.async_set_cache for the one UI settings key.
#[async_trait]
pub trait UiSettingsCache: Send + Sync {
    async fn store(&self, settings: &UiSettingsDict, ttl: f64);
}

// asyncio.create_task(create_config_audit_log(...)): the caller never waits for the row.
pub trait UiSettingsAudit: Send + Sync {
    fn schedule_patch(
        &self,
        before: &UiSettingsDict,
        after: &UiSettingsDict,
        caller: &CallerIdentity,
    );
}

// B1659's helpers take a sized flag; the state holds a trait object.
pub struct FlagRef<'flag>(pub &'flag dyn PtuCostFlag);

#[async_trait]
impl PtuAttribution for FlagRef<'_> {
    async fn enabled(&self) -> bool {
        self.0.enabled().await
    }
}

impl PtuCostFlag for FlagRef<'_> {
    fn configured(&self) -> bool {
        self.0.configured()
    }
}
