use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::sync::{Arc, Mutex as SyncMutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::auth_common_checks::parse_block_unpriced;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_server_mcp::proxy_config_state::database::{ConfigStateDatabase, SectionWrite};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config as save_proxy_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_spend::cost_settings_routes::port::{
    ConfigOverlayPort, ConfigOverlayPortError, ConfigSnapshot, LitellmSettingUpdate,
};
use tokio::sync::Mutex;

use super::overlay::error::reload;
use crate::config_overlay_port::ConfigOverlayPort as SharedOverlayPort;
use crate::config_overlay_port::runtime_overrides::RuntimeOverrides;
use crate::settings_services::keys::SettingKey;
use crate::settings_services::ports::LitellmSettingPublisher;

const BLOCK_UNPRICED: &str = "block_requests_for_models_without_pricing";

pub struct LiveCostInputs {
    pub overrides: Arc<RuntimeOverrides>,
    pub config: Arc<Mutex<ProxyConfigState>>,
    pub database: Option<Arc<dyn ConfigStateDatabase>>,
    pub overlay: Arc<dyn SharedOverlayPort>,
    pub environment: BTreeMap<String, String>,
    pub block_unpriced: bool,
}

pub struct LiveCostSettings {
    pub inputs: LiveCostInputs,
}

// save_config hands back the persisted sections it applied through the database it was given, so the live state can replay them after the save
struct CapturingDatabase<'backing> {
    inner: &'backing dyn ConfigStateDatabase,
    persisted: SyncMutex<Vec<(Section, BTreeMap<String, JsonValue>)>>,
}

impl CapturingDatabase<'_> {
    fn take_persisted(&self) -> Vec<(Section, BTreeMap<String, JsonValue>)> {
        let mut persisted = self
            .persisted
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        take(&mut *persisted)
    }
}

#[async_trait]
impl ConfigStateDatabase for CapturingDatabase<'_> {
    fn seal_environment(
        &self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, JsonValue>, ConfigStateError> {
        self.inner.seal_environment(values)
    }

    async fn merge_section(
        &self,
        write: &SectionWrite,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        let written = self.inner.merge_section(write).await?;
        if let Some(values) = &written {
            self.persisted
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((write.section, values.clone()));
        }
        Ok(written)
    }

    async fn insert_config(&self, rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        self.inner.insert_config(rows).await
    }

    async fn merge_environment_variables(
        &self,
        sealed: &BTreeMap<String, JsonValue>,
        deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        self.inner
            .merge_environment_variables(sealed, deleted)
            .await
    }
}

// replace_snapshot only for the keys the save changed, so a concurrent edit to another key still lands
fn apply_saved_snapshot(
    current: &mut BTreeMap<String, JsonValue>,
    before: &BTreeMap<String, JsonValue>,
    saved: &BTreeMap<String, JsonValue>,
) {
    for (key, previous) in before {
        if current.get(key) != Some(previous) {
            continue;
        }
        if let Some(value) = saved.get(key) {
            current.insert(key.clone(), value.clone());
        } else {
            current.remove(key);
        }
    }
    for (key, value) in saved {
        if !before.contains_key(key) {
            current.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

#[async_trait]
impl ConfigOverlayPort for LiveCostSettings {
    fn database_connected(&self) -> bool {
        self.inputs.database.is_some()
    }

    async fn store_model_in_db(&self) -> bool {
        self.inputs.config.lock().await.store_model_in_db_enabled()
    }

    fn block_unpriced(&self) -> bool {
        self.inputs
            .overrides
            .current(BLOCK_UNPRICED, &self.inputs.block_unpriced, |value| {
                parse_block_unpriced(value, &self.inputs.environment)
            })
    }

    async fn reload_config(&self) -> Result<ConfigSnapshot, ConfigOverlayPortError> {
        let loaded = reload::<ConfigOverlayPortError>(self.inputs.overlay.as_ref()).await?;
        Ok(ConfigSnapshot {
            values: loaded.values,
            baseline: loaded.baseline,
        })
    }

    async fn save_config(&self, config: &mut ConfigSnapshot) -> Result<(), ConfigOverlayPortError> {
        let mut next = ConfigWithBaseline {
            values: config.values.clone(),
            baseline: config.baseline.clone(),
        };
        let mut staged = {
            let state = self.inputs.config.lock().await;
            ProxyConfigState {
                general_settings: state.general_settings.clone(),
                router_settings: state.router_settings.clone(),
                litellm_settings: state.litellm_settings.clone(),
                environment_variables: state.environment_variables.clone(),
                config_file_path: state.config_file_path.clone(),
                store_model_in_db: state.store_model_in_db,
                snapshot: state.snapshot.clone(),
            }
        };
        let before_snapshot = staged.snapshot.clone();
        let uses_database = self.inputs.database.is_some() && staged.store_model_in_db_enabled();
        let capture = self
            .inputs
            .database
            .as_deref()
            .map(|backing| CapturingDatabase {
                inner: backing,
                persisted: SyncMutex::new(Vec::new()),
            });
        let saved = match &capture {
            Some(database) => {
                let backing: &dyn ConfigStateDatabase = database;
                save_proxy_config(&mut staged, &mut next, false, Some(backing)).await
            }
            None => save_proxy_config(&mut staged, &mut next, false, None).await,
        };
        saved.map_err(|_error| ConfigOverlayPortError::Save)?;
        if uses_database {
            let mut state = self.inputs.config.lock().await;
            if let Some(database) = &capture {
                for (section, values) in database.take_persisted() {
                    state.apply_section_row(section, DbRow::from(section), values);
                }
            }
            apply_saved_snapshot(&mut state.snapshot, &before_snapshot, &staged.snapshot);
        }
        config.baseline = next.baseline;
        Ok(())
    }

    fn publish_setting(&self, update: LitellmSettingUpdate) {
        self.inputs.overrides.set(update.key, update.value);
    }
}

pub struct LiveSettingPublisher {
    pub overrides: Arc<RuntimeOverrides>,
}

impl LitellmSettingPublisher for LiveSettingPublisher {
    fn publish(&self, setting: SettingKey, value: &JsonValue) {
        match setting {
            SettingKey::DefaultInternalUserParams
            | SettingKey::DefaultTeamParams
            | SettingKey::McpToolSearch => {
                self.overrides.set(setting.as_str(), value.clone());
            }
            SettingKey::McpSemanticToolFilter | SettingKey::WebsearchInterceptionParams => (),
        }
    }
}

mod tests;
