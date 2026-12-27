use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_provider::regional_host_dispatch::gateway::runtime::{
    RegionalRuntime, RegionalRuntimeError,
};

use crate::state::shared::Shared;

// the one regional runtime a server builds; a configuration it cannot load fails here, at startup
pub struct Slot {
    pub runtime: Result<Arc<RegionalRuntime>, Arc<RegionalRuntimeError>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let runtime = RegionalRuntime::with_media(
            config,
            shared.media_client(config),
            Arc::clone(&shared.model_cost.load().catalog),
            shared.live_secrets.clone(),
        )
        .map(Arc::new)
        .map_err(Arc::new);
        Self { runtime }
    }
}
