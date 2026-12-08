use async_trait::async_trait;
use betterlite_server_management::model_info_v2::overlay::{
    ConfigOverlayPort, ConfigOverlayPortError,
};

// B8379's reload is not composed into this router yet, so a successful no-op keeps every answer identical.
pub(super) struct PendingConfigOverlay;

#[async_trait]
impl ConfigOverlayPort for PendingConfigOverlay {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}
