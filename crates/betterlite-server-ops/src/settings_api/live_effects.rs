use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::auth_common_checks::parse_block_unpriced;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::proxy_config_state::database::ConfigStateDatabase;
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
    inputs: LiveCostInputs,
}

impl LiveCostSettings {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10329 builds the live cost port through its fixed constructor
    pub const fn new(inputs: LiveCostInputs) -> Self {
        Self { inputs }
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
        let mut state = self.inputs.config.lock().await;
        let mut next = ConfigWithBaseline {
            values: config.values.clone(),
            baseline: config.baseline.clone(),
        };
        save_proxy_config(
            &mut state,
            &mut next,
            false,
            self.inputs.database.as_deref(),
        )
        .await
        .map_err(|_error| ConfigOverlayPortError::Save)?;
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

mod tests;
