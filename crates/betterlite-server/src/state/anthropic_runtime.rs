use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_provider::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, RuntimeError};

use crate::state::shared::Shared;

// the one Anthropic runtime a server builds; a configuration it cannot load fails here, at startup
pub struct Slot {
    pub(crate) raw: Arc<CatalogDerived<RawCatalog>>,
    pub runtime: Result<Arc<AnthropicRuntime>, Arc<RuntimeError>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let runtime = AnthropicRuntime::new(
            config,
            shared,
            Arc::clone(&shared.model_cost),
            Arc::clone(&shared.model_sync.beta_headers),
            shared.live_secrets.clone(),
        )
        .map(Arc::new)
        .map_err(Arc::new);
        let raw = runtime
            .as_ref()
            .map(|chat| Arc::clone(&chat.raw))
            .unwrap_or_default();
        Self { runtime, raw }
    }
}

mod tests;
