use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_provider::self_hosted_dispatch::runtime::{
    SelfHostedRuntime, SelfHostedRuntimeError,
};

use crate::state::shared::Shared;

// the one self-hosted runtime a server builds; a configuration it cannot load fails here, at startup
pub struct Slot {
    pub runtime: Result<Arc<SelfHostedRuntime>, Arc<SelfHostedRuntimeError>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let runtime = SelfHostedRuntime::with_media(
            config,
            shared.environment.clone(),
            shared.media_client(config),
            &shared.model_cost.load().catalog,
        )
        .map(Arc::new)
        .map_err(Arc::new);
        Self { runtime }
    }
}
