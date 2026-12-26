use std::sync::PoisonError;

use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::source::CatalogSnapshot as LookupSnapshot;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;

use super::construction::{CatalogEdit, CatalogStep, update_catalog};
use super::error::ProxyRouterError;
use super::model_info::RouterModelInfo;
use super::router::ProxyRouter;

// Router._replay_model_cost_registrations behind every cost map swap; a trait because multiple_inherent_impl leaves ProxyRouter its one inherent impl block in router.rs.
pub trait CostMapFollow {
    fn follow(&self, snapshot: &LookupSnapshot) -> Result<(), ProxyRouterError>;
}

impl CostMapFollow for ProxyRouter {
    // the registry takes the adopted map, then the unresolved entries, the served deployments and the persisted registrations go back over it
    fn follow(&self, snapshot: &LookupSnapshot) -> Result<(), ProxyRouterError> {
        let mut registry = self.registry.lock().unwrap_or_else(PoisonError::into_inner);
        let raw = serde_json::to_vec(&snapshot.cost_map.entries)?;
        registry.model_cost = serde_json::from_slice(&raw)?;
        registry.keys = ModelCostKeys::default();
        registry.provider_sets.add_known_models(&snapshot.catalog);
        let live = self.live_snapshot();
        let resolution = self.lookup.resolution(snapshot);
        let model_info = RouterModelInfo {
            cost_map: &snapshot.cost_map,
            resolution: &resolution,
            hf: &self.hf,
            snapshot: &live,
            metadata: &self.metadata,
        };
        let step = CatalogStep {
            construction: &self.construction,
            timezones: &self.timezones,
            model_info: &model_info,
        };
        let handle = CatalogHandle::new(self.catalog_snapshot());
        update_catalog(&step, &mut registry, &handle, CatalogEdit::Replay)?;
        *self.catalog.write().unwrap_or_else(PoisonError::into_inner) = handle.load_full();
        self.refresh_cost_map(&registry)?;
        self.store_live_cost(&registry.model_cost);
        drop(registry);
        self.group_info.clear();
        self.access_groups.clear();
        Ok(())
    }
}
