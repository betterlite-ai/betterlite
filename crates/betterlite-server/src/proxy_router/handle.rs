use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::error::ProxyRouterError;
use betterlite_router_ports::proxy_router::model_info::RouterMetadata;
use betterlite_router_ports::proxy_router::parts::RouterParts;

use super::router::ProxyRouter;
use crate::routing::routing_budgets::Slot;

// Only RouterHandle::install may fill the slot, so a database load cannot replace a configured router.
#[derive(Debug, Default)]
pub struct RouterSlot {
    held: RwLock<Installation>,
}

#[derive(Debug, Default)]
struct Installation {
    router: Option<Arc<ProxyRouter>>,
    model_cost: Option<Arc<CatalogStore>>,
}

#[derive(Debug, Default)]
pub struct RouterHandle {
    pub budgets: Arc<Slot>,
    pub slot: RouterSlot,
}

impl From<Arc<CatalogStore>> for RouterHandle {
    fn from(model_cost: Arc<CatalogStore>) -> Self {
        Self {
            budgets: Arc::default(),
            slot: RouterSlot {
                held: RwLock::new(Installation {
                    router: None,
                    model_cost: Some(model_cost),
                }),
            },
        }
    }
}

impl RouterHandle {
    #[must_use]
    pub fn new(router: Option<ProxyRouter>) -> Self {
        Self {
            budgets: Arc::default(),
            slot: RouterSlot {
                held: RwLock::new(Installation {
                    model_cost: router
                        .as_ref()
                        .map(|installed| Arc::clone(&installed.lookup.model_cost)),
                    router: router.map(Arc::new),
                }),
            },
        }
    }

    // A standalone handle has no lifespan to seed a store before construction.
    #[must_use]
    pub fn cost_store(&self) -> Arc<CatalogStore> {
        let mut held = self
            .slot
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let store = held
            .model_cost
            .get_or_insert_with(|| Arc::new(CatalogStore::bundled()));
        Arc::clone(store)
    }

    #[must_use]
    pub fn get(&self) -> Option<Arc<ProxyRouter>> {
        let held = self
            .slot
            .held
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let router = held.router.clone();
        drop(held);
        router
    }

    // The database sync installs a router only while the handle is empty, so a loaded config always wins.
    #[must_use]
    pub fn install(&self, router: ProxyRouter) -> bool {
        let mut held = self
            .slot
            .held
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if held.router.is_some() {
            return false;
        }
        // A reload between construction and installation saw an empty slot.
        let current = router.lookup.model_cost.load();
        if !Arc::ptr_eq(&current, &router.lookup_snapshot)
            && let Err(error) = router.follow(&current)
        {
            tracing::error!(%error, "could not catch up with the catalog during installation");
            return false;
        }
        held.model_cost = Some(Arc::clone(&router.lookup.model_cost));
        held.router = Some(Arc::new(router));
        true
    }

    // RouterParts::from_config drops the deployment default limits, so the auth limit section supplies them by model_list position.
    pub fn install_from_config(
        &self,
        config: &Config,
        cache_enabled: bool,
        construction: RouterConstruction,
    ) -> Result<bool, ProxyRouterError> {
        let mut parts = RouterParts::from_config(config, cache_enabled, construction);
        let limits = &config.sections.auth_limit_inputs.deployments;
        for (entry, declared) in parts.entries.iter_mut().zip(limits) {
            if let Some(value) = &declared.default_api_key_rpm_limit {
                entry
                    .litellm_params
                    .insert("default_api_key_rpm_limit".to_owned(), value.clone());
            }
            if let Some(value) = &declared.default_api_key_tpm_limit {
                entry
                    .litellm_params
                    .insert("default_api_key_tpm_limit".to_owned(), value.clone());
            }
        }
        let router =
            ProxyRouter::build_over(parts, self.cost_store(), RouterMetadata::CostMapOnly)?;
        Ok(self.install(router))
    }
}
