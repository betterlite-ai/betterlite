use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::table_ops::ConfigParamInvalidator;

use crate::coordination_redis_routes::settings::{GENERAL_SETTINGS_PARAM, SettingsFailure};

// LiteLLM awaits invalidate_config_param after the save and before the audit record.
#[async_trait]
pub trait GeneralSettingsInvalidation: Send + Sync {
    async fn invalidate(&self) -> Result<(), SettingsFailure>;
}

// B8397's evict-and-publish invalidator; its own run is infallible, the route still orders it before the audit.
pub struct ConfigParamInvalidation {
    pub invalidator: Arc<dyn ConfigParamInvalidator>,
}

#[async_trait]
impl GeneralSettingsInvalidation for ConfigParamInvalidation {
    async fn invalidate(&self) -> Result<(), SettingsFailure> {
        self.invalidator
            .invalidate_param(GENERAL_SETTINGS_PARAM)
            .await;
        Ok(())
    }
}
