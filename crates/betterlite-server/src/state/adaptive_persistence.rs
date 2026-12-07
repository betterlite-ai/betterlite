use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::adaptive_classification as section;
use betterlite_config::types::Config;
use betterlite_router::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterPreferences,
};
use betterlite_router::adaptive_classification::error::AdaptiveClassificationError;
use betterlite_router::adaptive_persistence::error::AdaptivePersistenceError;
use betterlite_router::adaptive_persistence::lifecycle::start;
use betterlite_router::adaptive_persistence::load::load_state_from_db;
use betterlite_router::adaptive_persistence::service::{
    AdaptivePersistence, AdaptivePersistenceParts,
};
use betterlite_router::adaptive_selection::default_preferences;
use betterlite_router::bandit_math::sampler::QualitySampler;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysError, SysRng};
use rust_decimal::Decimal;
use thiserror::Error;

use crate::app::spend::cli_writer_store;
use crate::routing::adaptive_persistence::PostgresAdaptiveStore;
use crate::state::ServerState;
use crate::state::shared::Shared;

mod tests;

pub type Installed = Arc<AdaptivePersistence<PostgresAdaptiveStore>>;

#[derive(Debug, Error)]
pub enum AdaptivePersistenceSetupError {
    #[error(transparent)]
    Classification(#[from] AdaptiveClassificationError),
    #[error(transparent)]
    Persistence(#[from] AdaptivePersistenceError),
    #[error("the adaptive router sampler cannot be seeded from the OS: {0}")]
    Seeding(#[from] SysError),
}

// One installed service per adaptive router's model name, called from the composition root
pub struct Slot {
    deployments: Vec<section::Deployment>,
    services: Mutex<IndexMap<String, Installed>>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            deployments: config
                .sections
                .adaptive_classification
                .deployments
                .iter()
                .flatten()
                .cloned()
                .collect(),
            services: Mutex::new(IndexMap::new()),
        }
    }

    // proxy_server.py's boot: load the persisted deltas over the priors and start the 10-second flusher
    pub async fn service(
        &self,
        state: &Arc<ServerState>,
        router_name: &str,
        costs: IndexMap<String, Decimal>,
    ) -> Result<Option<Installed>, AdaptivePersistenceSetupError> {
        {
            let services = self.services.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(service) = services.get(router_name) {
                return Ok(Some(Arc::clone(service)));
            }
        }
        let Some(parts) = self.parts(router_name, costs)? else {
            return Ok(None);
        };
        let Some(store) = cli_writer_store(state) else {
            return Ok(None);
        };
        let service = Arc::new(AdaptivePersistence::new(
            Arc::new(PostgresAdaptiveStore { store }),
            parts,
        )?);
        let _report = load_state_from_db(&service).await;
        start(&service);
        self.services
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(router_name.to_owned(), Arc::clone(&service));
        Ok(Some(service))
    }

    fn parts(
        &self,
        router_name: &str,
        costs: IndexMap<String, Decimal>,
    ) -> Result<Option<AdaptivePersistenceParts>, AdaptivePersistenceSetupError> {
        let Some(deployment) = self
            .deployments
            .iter()
            .find(|deployment| deployment.model_name == router_name)
        else {
            return Ok(None);
        };
        let Some(raw_config) = deployment.config.as_ref() else {
            return Ok(None);
        };
        let config = AdaptiveRouterConfig::resolve(raw_config)?;
        let mut preferences = IndexMap::with_capacity(config.available_models.len());
        for model in &config.available_models {
            let raw = self
                .deployments
                .iter()
                .find(|candidate| &candidate.model_name == model)
                .and_then(|candidate| candidate.preferences.as_ref());
            let resolved = match raw {
                Some(resolved_raw) => AdaptiveRouterPreferences::resolve(resolved_raw)?,
                None => default_preferences(),
            };
            preferences.insert(model.clone(), resolved);
        }
        Ok(Some(AdaptivePersistenceParts {
            router_name: router_name.to_owned(),
            config,
            preferences,
            costs,
            sampler: QualitySampler::Beta(Box::new(StdRng::try_from_rng(&mut SysRng)?)),
        }))
    }
}
