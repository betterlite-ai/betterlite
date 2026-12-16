use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::mem::take;
use std::sync::{Arc, Mutex as SyncMutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::auth_common_checks::parse_block_unpriced;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_server_mcp::proxy_config_state::database::{ConfigStateDatabase, SectionWrite};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config as save_proxy_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_spend::cost_settings_routes::port::{
    ConfigOverlayPort, ConfigOverlayPortError, ConfigSnapshot, LitellmSettingUpdate,
};
use tokio::sync::Mutex;

use self::reconcile::{StoredRows, replay_persisted, stored_rows};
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

impl LiveCostSettings {
    async fn stage(&self) -> (ProxyConfigState, StoredRows) {
        let state = self.inputs.config.lock().await;
        let before_rows = stored_rows(&state);
        let staged = ProxyConfigState {
            general_settings: state.general_settings.clone(),
            router_settings: state.router_settings.clone(),
            litellm_settings: state.litellm_settings.clone(),
            environment_variables: SettingsStore::from(Section::EnvironmentVariables),
            config_file_path: state.config_file_path.clone(),
            store_model_in_db: state.store_model_in_db,
            snapshot: state.snapshot.clone(),
        };
        drop(state);
        (staged, before_rows)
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
        let Some(inner) = self.inputs.database.as_deref() else {
            return Err(ConfigOverlayPortError::Save);
        };
        let _permit = self
            .inputs
            .overrides
            .cost_writer
            .acquire()
            .await
            .map_err(|_error| ConfigOverlayPortError::Save)?;
        let (mut staged, before_rows) = self.stage().await;
        // Storage can change during reload. A cost PATCH must never write resolved settings to YAML.
        if !staged.store_model_in_db_enabled() {
            return Err(ConfigOverlayPortError::Save);
        }
        let ConfigSnapshot { values, baseline } = config.clone();
        let mut next = ConfigWithBaseline { values, baseline };
        let before_snapshot = config
            .baseline
            .as_ref()
            .map_or_else(|| Cow::Owned(staged.snapshot()), Cow::Borrowed);
        let capture = CapturingDatabase {
            inner,
            persisted: SyncMutex::new(Vec::new()),
        };
        save_proxy_config(&mut staged, &mut next, false, Some(&capture))
            .await
            .map_err(|_error| ConfigOverlayPortError::Save)?;
        let mut state = self.inputs.config.lock().await;
        replay_persisted(
            &mut state,
            &before_rows,
            capture.take_persisted(),
            &before_snapshot,
            staged.snapshot,
        );
        drop(state);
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

mod reconcile;
mod tests;
