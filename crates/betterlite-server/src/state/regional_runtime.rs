use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_provider::regional_host_dispatch::gateway::runtime::{
    RegionalRuntime, RegionalRuntimeError,
};

use crate::state::shared::Shared;
use crate::state::user_url_policy::live_policy;

// the one regional runtime a server builds; a configuration it cannot load fails here, at startup
pub struct Slot {
    pub runtime: Result<Arc<RegionalRuntime>, Arc<RegionalRuntimeError>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let runtime = RegionalRuntime::new(
            config,
            &shared.client,
            Arc::clone(&shared.bundled_catalog),
            live_policy(shared, config),
            shared.live_secrets.clone(),
        )
        .map(Arc::new)
        .map_err(Arc::new);
        Self { runtime }
    }
}
