use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use async_trait::async_trait;
use betterlite_server_management::{
    allowed_ip_routes::overlay as ips, sso_settings_routes::state as sso,
    ui_theme_routes::ports as theme,
};
use betterlite_server_spend::cost_settings_routes::port as cost;
use std::sync::Arc;

pub(super) struct ReloadOverlay(pub(super) Arc<dyn ConfigOverlayPort>);

#[async_trait]
impl sso::ConfigOverlayPort for ReloadOverlay {
    async fn reload_config(&self) -> Result<(), sso::ConfigOverlayPortError> {
        self.0
            .reload_config()
            .await
            .map(|_| ())
            .map_err(|error| match error {
                ConfigOverlayPortError::DatabaseUnavailable => {
                    sso::ConfigOverlayPortError::DatabaseUnavailable
                }
                ConfigOverlayPortError::Reload => sso::ConfigOverlayPortError::Reload,
                ConfigOverlayPortError::PassThrough => sso::ConfigOverlayPortError::PassThrough,
            })
    }
}

#[async_trait]
impl theme::ConfigOverlayPort for ReloadOverlay {
    async fn reload_config(&self) -> Result<theme::ReloadedConfig, theme::ConfigOverlayPortError> {
        let loaded = self.0.reload_config().await.map_err(|error| match error {
            ConfigOverlayPortError::DatabaseUnavailable => {
                theme::ConfigOverlayPortError::DatabaseUnavailable
            }
            ConfigOverlayPortError::Reload => theme::ConfigOverlayPortError::Reload,
            ConfigOverlayPortError::PassThrough => theme::ConfigOverlayPortError::PassThrough,
        })?;
        Ok(theme::ReloadedConfig {
            values: loaded.values,
            baseline: loaded.baseline,
        })
    }
}

pub(super) struct IpOverlay {
    pub(super) reload: Arc<dyn ConfigOverlayPort>,
    pub(super) effects: Arc<dyn ips::ConfigOverlayPort>,
}

#[async_trait]
impl ips::ConfigOverlayPort for IpOverlay {
    async fn reload_config(&self) -> Result<ips::ConfigValues, ips::ConfigOverlayPortError> {
        self.reload
            .reload_config()
            .await
            .map(|loaded| loaded.values)
            .map_err(|error| match error {
                ConfigOverlayPortError::DatabaseUnavailable => {
                    ips::ConfigOverlayPortError::DatabaseUnavailable
                }
                ConfigOverlayPortError::Reload => ips::ConfigOverlayPortError::Reload,
                ConfigOverlayPortError::PassThrough => ips::ConfigOverlayPortError::PassThrough,
            })
    }
    async fn save_config(
        &self,
        config: ips::ConfigValues,
    ) -> Result<(), ips::ConfigOverlayPortError> {
        self.effects.save_config(config).await
    }
}

pub(super) struct CostOverlay {
    pub(super) reload: Arc<dyn ConfigOverlayPort>,
    pub(super) effects: Arc<dyn cost::ConfigOverlayPort>,
}

#[async_trait]
impl cost::ConfigOverlayPort for CostOverlay {
    fn database_connected(&self) -> bool {
        self.effects.database_connected()
    }
    fn store_model_in_db(&self) -> bool {
        self.effects.store_model_in_db()
    }
    fn block_unpriced(&self) -> bool {
        self.effects.block_unpriced()
    }
    async fn reload_config(&self) -> Result<cost::ConfigSnapshot, cost::ConfigOverlayPortError> {
        let loaded = self
            .reload
            .reload_config()
            .await
            .map_err(|error| match error {
                ConfigOverlayPortError::DatabaseUnavailable => {
                    cost::ConfigOverlayPortError::DatabaseUnavailable
                }
                ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough => {
                    cost::ConfigOverlayPortError::Reload
                }
            })?;
        Ok(cost::ConfigSnapshot {
            values: loaded.values,
            baseline: loaded.baseline,
        })
    }
    async fn save_config(
        &self,
        config: &mut cost::ConfigSnapshot,
    ) -> Result<(), cost::ConfigOverlayPortError> {
        self.effects.save_config(config).await
    }
    fn publish_setting(&self, update: cost::LitellmSettingUpdate) {
        self.effects.publish_setting(update);
    }
}
