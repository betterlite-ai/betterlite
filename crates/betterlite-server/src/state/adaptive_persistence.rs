use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::adaptive_persistence::lifecycle::start;
use betterlite_router::adaptive_persistence::load::load_state_from_db;
use betterlite_router::adaptive_persistence::service::{
    AdaptivePersistence, AdaptivePersistenceParts,
};
use indexmap::IndexMap;

use crate::app::spend::cli_writer_store;
use crate::routing::adaptive_persistence::PostgresAdaptiveStore;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod tests;

pub type Installed = Arc<AdaptivePersistence<PostgresAdaptiveStore>>;

// One installed service per adaptive router's model name, called from the composition root
pub struct Slot {
    services: Mutex<IndexMap<String, Installed>>,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            services: Mutex::new(IndexMap::new()),
        }
    }

    // the service already installed for this router name, which the state route reads its queue from
    #[must_use]
    pub fn installed(&self, router_name: &str) -> Option<Installed> {
        let services = self.services.lock().unwrap_or_else(PoisonError::into_inner);
        services.get(router_name).map(Arc::clone)
    }

    // proxy_server.py's boot: load the persisted deltas over the router's own priors and start the 10-second flusher
    pub async fn service(
        &self,
        state: &Arc<ServerState>,
        parts: AdaptivePersistenceParts,
    ) -> Result<Option<Installed>, AdaptivePersistenceError> {
        {
            let services = self.services.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(service) = services.get(&parts.router_name) {
                return Ok(Some(Arc::clone(service)));
            }
        }
        let Some(store) = cli_writer_store(state) else {
            return Ok(None);
        };
        let router_name = parts.router_name.clone();
        let service = Arc::new(AdaptivePersistence::new(
            Arc::new(PostgresAdaptiveStore { store }),
            parts,
        )?);
        let _report = load_state_from_db(&service).await;
        start(&service);
        self.services
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(router_name, Arc::clone(&service));
        Ok(Some(service))
    }
}
