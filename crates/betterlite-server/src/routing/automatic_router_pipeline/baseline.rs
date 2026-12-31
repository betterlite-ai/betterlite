use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, Weak};

use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    JsonObject, ModelCostEntries, ModelInfoLookup, ModelRegistry,
};
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::routing_baselines::baseline::{
    Baseline, BaselineResolver, hardest_tier_models,
};
use betterlite_router::strategy_registration::complexity::ComplexityStrategy;
use betterlite_router::strategy_registration::registry::{Registries, StrategyKey};
use betterlite_router_ports::proxy_router::model_info::tables::live_registration_info;
use tokio::sync::OnceCell;

use super::{Attempt, RouterRouteEmbedder};

// Each tagged router prices the hardest tier once. Publishing a new registry retires the old prices.
#[derive(Default)]
pub(in crate::routing) struct Baselines {
    owner: Weak<Registries<RouterRouteEmbedder>>,
    slots: BTreeMap<StrategyKey, Arc<OnceCell<Option<Baseline>>>>,
}

impl ModelInfoLookup for Attempt<'_> {
    async fn get_model_info(
        &self,
        model: &str,
        model_cost: &JsonObject,
        keys: &mut ModelCostKeys,
    ) -> Option<JsonObject> {
        live_registration_info(self.service.router, model, model_cost, keys).await
    }

    fn clear_caches(&self) {
        self.service.router.live_snapshot().clear_caches();
    }
}

pub(super) async fn resolve(
    attempt: &Attempt<'_>,
    strategy: &ComplexityStrategy,
    marker: Option<&DeploymentSpec>,
) -> Option<Baseline> {
    let owner = Arc::downgrade(&attempt.snapshot.strategies);
    let key = StrategyKey {
        model_name: strategy.model_name.clone(),
        tags: marker
            .map(|row| deployment_tags(&row.to_json()))
            .unwrap_or_default(),
    };
    let cell = {
        let mut cache = attempt
            .live
            .baselines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !cache.owner.ptr_eq(&owner) {
            cache.owner = owner;
            cache.slots.clear();
        }
        Arc::clone(cache.slots.entry(key).or_default())
    };
    cell.get_or_init(|| price(attempt, strategy)).await.clone()
}

async fn price(attempt: &Attempt<'_>, strategy: &ComplexityStrategy) -> Option<Baseline> {
    let groups = hardest_tier_models(&strategy.resolved.tiers);
    let names: Vec<&str> = groups.iter().map(String::as_str).collect();
    let service = attempt.service;
    let cost = service.state.cost_service.service.as_ref().ok()?;
    let snapshot = cost.lookup.model_cost.load();
    let resolution = cost.lookup.resolution(&snapshot);
    let model_cost = service
        .router
        .registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .model_cost
        .clone();
    let mut registry = ModelRegistry {
        model_cost,
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    };
    let mut resolver = BaselineResolver {
        deployments: &attempt.snapshot.catalog.models,
        registry: &mut registry,
        lookup: attempt,
        prices: &cost.lookup,
        database: &cost.database,
    };
    let now = service.state.virtual_key_auth.clock.now();
    resolver.resolve(&names, &resolution, now).await
}
