#![cfg(any(test, feature = "testing"))]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::server_registries::offline::pass_through_state;

use crate::state::shared::SharedConfigSync;

// a proxy with no stored config rows reloads to the empty config and has no stored pass-through endpoints to serve
struct NoStoredConfig;

#[async_trait]
impl ConfigOverlayPort for NoStoredConfig {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Ok(ConfigWithBaseline::default())
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

impl SharedConfigSync {
    // the group a test builds a ServerState over: no pass-through routes or credentials, no stored config and no overrides
    #[must_use]
    pub fn offline() -> Self {
        Self {
            pass_through: Arc::new(pass_through_state()),
            config_overlay: Arc::new(NoStoredConfig),
            runtime_overrides: Arc::default(),
        }
    }
}
