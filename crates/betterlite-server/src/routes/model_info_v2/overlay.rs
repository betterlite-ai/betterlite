use async_trait::async_trait;
use betterlite_server_management::model_info_v2::overlay::{
    ConfigOverlayPort, ConfigOverlayPortError,
};

// B8379's config reload lives in the binary crate, which does not hand it to this router yet. The handler drops the reloaded
// config, so a successful no-op reload keeps every answer identical until that composition lands.
pub(super) struct PendingConfigOverlay;

#[async_trait]
impl ConfigOverlayPort for PendingConfigOverlay {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}
