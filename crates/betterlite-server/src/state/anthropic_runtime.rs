use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_provider::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, RuntimeError};
use betterlite_provider::live_catalog::LiveCatalog;

use crate::state::shared::Shared;
use crate::state::user_url_policy::live_policy;

// the one Anthropic runtime a server builds; a configuration it cannot load fails here, at startup
pub struct Slot {
    pub runtime: Result<Arc<AnthropicRuntime>, Arc<RuntimeError>>,
    // the runtime's live cost map and its derived RawCatalog, which the Messages host shares
    pub catalogs: LiveCatalog,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let catalogs = LiveCatalog::from(Arc::clone(&shared.model_cost));
        let runtime = AnthropicRuntime::new(
            config,
            &shared.client,
            catalogs.clone(),
            Arc::clone(&shared.model_sync.beta_headers),
            live_policy(shared, config),
        )
        .map(Arc::new)
        .map_err(Arc::new);
        Self { runtime, catalogs }
    }
}

mod tests;
