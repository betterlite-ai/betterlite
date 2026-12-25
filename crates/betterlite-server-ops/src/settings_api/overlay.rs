use self::error::reload;
use crate::config_overlay_port::ConfigOverlayPort;

use async_trait::async_trait;
use betterlite_server_management::{
    allowed_ip_routes::overlay as ips, model_info_v2::overlay as model_info,
    sso_settings_routes::state as sso, ui_theme_routes::ports as theme,
};
use betterlite_server_spend::cost_settings_routes::port as cost;
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;

pub(super) mod error;

pub struct ReloadOverlay(pub Arc<dyn ConfigOverlayPort>);

#[async_trait]
impl sso::ConfigOverlayPort for ReloadOverlay {
    async fn reload_config(&self) -> Result<(), sso::ConfigOverlayPortError> {
        reload::<sso::ConfigOverlayPortError>(self.0.as_ref())
            .await
            .map(|_| ())
    }
}

#[async_trait]
impl theme::ConfigOverlayPort for ReloadOverlay {
    async fn reload_config(&self) -> Result<theme::ReloadedConfig, theme::ConfigOverlayPortError> {
        let loaded = reload::<theme::ConfigOverlayPortError>(self.0.as_ref()).await?;
        Ok(theme::ReloadedConfig {
            values: loaded.values,
            baseline: loaded.baseline,
        })
    }
}

#[async_trait]
impl model_info::ConfigOverlayPort for ReloadOverlay {
    async fn reload_config(&self) -> Result<(), model_info::ConfigOverlayPortError> {
        reload::<model_info::ConfigOverlayPortError>(self.0.as_ref())
            .await
            .map(|_| ())
    }
}

pub(super) struct IpOverlay {
    pub(super) reload: Arc<dyn ConfigOverlayPort>,
    pub(super) effects: Arc<dyn ips::ConfigOverlayPort>,
}

#[async_trait]
impl ips::ConfigOverlayPort for IpOverlay {
    async fn reload_config(&self) -> Result<ips::ConfigValues, ips::ConfigOverlayPortError> {
        reload::<ips::ConfigOverlayPortError>(self.reload.as_ref())
            .await
            .map(|loaded| loaded.values)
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
    async fn acquire_writer(&self) -> Result<OwnedSemaphorePermit, cost::ConfigOverlayPortError> {
        self.effects.acquire_writer().await
    }

    fn database_connected(&self) -> bool {
        self.effects.database_connected()
    }
    async fn store_model_in_db(&self) -> bool {
        self.effects.store_model_in_db().await
    }
    fn block_unpriced(&self) -> bool {
        self.effects.block_unpriced()
    }
    async fn reload_config(&self) -> Result<cost::ConfigSnapshot, cost::ConfigOverlayPortError> {
        let loaded = reload::<cost::ConfigOverlayPortError>(self.reload.as_ref()).await?;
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
