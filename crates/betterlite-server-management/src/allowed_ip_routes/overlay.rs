use std::collections::BTreeMap;

use super::{
    ALLOWED_IPS,
    error::AllowedIpError,
    service::{RuntimeEdit, edit_runtime},
    state::AllowedIpState,
};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use std::sync::PoisonError;

pub type ConfigValues = BTreeMap<String, JsonValue>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigOverlayPortError {
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("the config could not be reloaded")]
    Reload,
    #[error("the pass-through endpoints could not be served")]
    PassThrough,
}

// get_config and save_config live in the binary crate this crate cannot depend on, so the routes reach them through this port
#[async_trait]
pub trait ConfigOverlayPort: Send + Sync {
    fn allowed_ips(&self, state: &AllowedIpState) -> Result<JsonValue, AllowedIpError> {
        let local = state
            .general_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(local.get(ALLOWED_IPS).cloned().unwrap_or(JsonValue::Null))
    }

    async fn edit_ips(
        &self,
        state: &AllowedIpState,
        ip: &str,
        edit: RuntimeEdit,
    ) -> Result<bool, AllowedIpError> {
        let mut local = state
            .general_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        edit_runtime(&mut local, ip, edit)?;
        Ok(state.store_model_in_db)
    }

    async fn reload_config(&self) -> Result<ConfigValues, ConfigOverlayPortError>;

    async fn save_config(&self, config: ConfigValues) -> Result<(), ConfigOverlayPortError>;
}
