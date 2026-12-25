use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_provider::self_hosted_dispatch::runtime::{
    SelfHostedRuntime, SelfHostedRuntimeError,
};

use crate::state::shared::Shared;
use crate::state::user_url_policy::live_policy;

// the one self-hosted runtime a server builds; a configuration it cannot load fails here, at startup
pub struct Slot {
    pub runtime: Result<Arc<SelfHostedRuntime>, Arc<SelfHostedRuntimeError>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let runtime = SelfHostedRuntime::new(
            config,
            shared.environment.clone(),
            &Arc::new(shared.client.clone()),
            &shared.model_cost.load().catalog,
            live_policy(shared, config),
        )
        .map(Arc::new)
        .map_err(Arc::new);
        Self { runtime }
    }
}
